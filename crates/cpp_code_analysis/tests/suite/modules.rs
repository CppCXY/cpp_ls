//! The module graph: resolving imports, and being honest when they do not resolve.
//!
//! Two themes run through this file. The first is that **an unresolved import is not an absent one** — a
//! module may be shipped as a prebuilt BMI with no source in the project, which is the normal state of
//! `import std;`, so every failure outcome exists to keep "I could not find it" apart from "it is not
//! there". The second is that the **reverse edge is the point**: a change to a module interface unit has to
//! name the files that must be re-analysed without re-scanning the project.

use crate::parse_with_directives;
use cpp_code_analysis::IncludePath;
use cpp_code_analysis::Known;
use cpp_code_analysis::file;
use cpp_code_analysis::{
    CompilerConfig, FileProvider, ImportEdge, ImportOutcome, ImportTarget, MAX_IMPORT_DEPTH,
    MemoryFiles, ModuleGraph, ModuleUnit, PathInterner, Session, scan_imports,
};
use cpp_parser::ParserConfig;
use cpp_parser::SourceRange;
use std::path::Path;

/// Scan from a named root, with no compiler configuration.
fn scan(files: &MemoryFiles, root: &str) -> (ModuleGraph, PathInterner) {
    scan_with(files, root, &CompilerConfig::new())
}

/// Scan from a named root under a given configuration.
fn scan_with(
    files: &MemoryFiles,
    root: &str,
    config: &CompilerConfig,
) -> (ModuleGraph, PathInterner) {
    let source = files.read(Path::new(root)).expect("the root exists");
    let tree = parse_with_directives(&source, ParserConfig::default());

    let mut interner = PathInterner::new(files.is_case_insensitive());
    let graph = scan_imports(&tree, Path::new(root), files, config, &mut interner);

    (graph, interner)
}

/// The files the scan read, as paths.
fn analysed(graph: &ModuleGraph, interner: &PathInterner) -> Vec<String> {
    graph
        .analysed
        .iter()
        .filter_map(|file| interner.path(*file))
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .collect()
}

/// The imports of a file, collected so a test can index and measure them.
///
/// The library hands back an iterator; a test almost always wants to assert on the whole list, and collecting
/// in one place keeps that noise out of every case.
fn imports_of<'a>(
    graph: &'a ModuleGraph,
    interner: &PathInterner,
    file: &str,
) -> Vec<&'a ImportEdge> {
    let id = interner.get(Path::new(file)).unwrap_or_else(|| {
        panic!(
            "{file} is not in the graph; analysed: {:?}",
            analysed(graph, interner)
        )
    });

    graph.imports_of(id).collect()
}

/// An import outcome as a short readable string, so a failure names the state rather than a variant index.
fn outcome_of(graph: &ModuleGraph, file: &str, interner: &PathInterner) -> String {
    let id = interner.get(Path::new(file)).unwrap_or_else(|| {
        panic!(
            "{file} is not in the graph; analysed: {:?}",
            analysed(graph, interner)
        )
    });

    let edge = graph
        .imports_of(id)
        .next()
        .unwrap_or_else(|| panic!("{file} imports nothing; edges: {:?}", graph.edges));

    match &edge.outcome {
        ImportOutcome::Resolved(target) => format!(
            "resolved to {}",
            interner
                .path(*target)
                .map(|path| path.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default()
        ),
        other => other.describe(),
    }
}

// ============================================================================
// The conventional layout
// ============================================================================

/// The layout every build system uses: the interface unit is named after the module.
///
/// `m` → `m.cppm` beside the importing file. This is the cheap path, and it is worth pinning that it works
/// without any project scan: resolution that needed one would be per-keystroke work proportional to the
/// project.
#[test]
fn an_import_resolves_through_the_naming_convention() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import m;\nint main() {}\n")
        .with_file("m.cppm", "export module m;\nexport int f();\n");

    let (graph, interner) = scan(&files, "main.cpp");

    assert_eq!(
        outcome_of(&graph, "main.cpp", &interner),
        "resolved to m.cppm"
    );
    assert_eq!(analysed(&graph, &interner), vec!["main.cpp", "m.cppm"]);
}

/// A dotted module name is looked for as a path: `my.mod` → `my/mod.cppm`.
///
/// The flat spelling `my.mod.cppm` is tried too, because plenty of projects keep modules in one directory —
/// both are proposals confirmed by parsing, so trying both costs a failed read and never a wrong answer.
#[test]
fn a_dotted_module_name_resolves_by_path() {
    for layout in ["my/mod.cppm", "my.mod.cppm"] {
        let files = MemoryFiles::new()
            .with_file("main.cpp", "import my.mod;\n")
            .with_file(layout, "export module my.mod;\n");

        let (graph, interner) = scan(&files, "main.cpp");

        assert_eq!(
            outcome_of(&graph, "main.cpp", &interner),
            format!("resolved to {layout}"),
            "layout {layout:?}"
        );
    }
}

/// A module reached through another module is in the graph too.
///
/// Transitive resolution is what makes the reverse edges complete: `main` imports `a`, `a` imports `b`, and
/// a change to `b` has to reach `main` even though `main` never names it.
#[test]
fn imports_are_followed_transitively() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import a;\n")
        .with_file("a.cppm", "export module a;\nimport b;\nexport int f();\n")
        .with_file("b.cppm", "export module b;\nexport int g();\n");

    let (graph, interner) = scan(&files, "main.cpp");

    assert_eq!(
        analysed(&graph, &interner),
        vec!["main.cpp", "a.cppm", "b.cppm"]
    );
    assert_eq!(graph.units.len(), 2, "two module units: {:?}", graph.units);
}

/// Every unit kind is recorded with the module it belongs to.
///
/// The partition is reached by **importing** it, which is the only way anything reaches a partition: a
/// partition is not a module, so nothing outside `m` can name it, and a scan that is not following `m`'s own
/// imports has no reason to read its files. `import :part` inside `m` is what makes `m:part` part of the
/// graph — and the file is named `m-part.cppm` rather than `m:part.cppm`, which the convention has to
/// translate.
#[test]
fn units_carry_their_module_and_partition() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import m;\n")
        .with_file("m.cppm", "export module m;\nimport :part;\n")
        .with_file("m-part.cppm", "export module m:part;\n");

    let (graph, _) = scan(&files, "main.cpp");

    let names: Vec<String> = graph
        .units
        .iter()
        .map(|unit| format!("{} ({})", unit.qualified_name(), unit.unit.describe()))
        .collect();

    assert_eq!(
        names,
        vec![
            "m (module interface unit)".to_string(),
            "m:part (module partition interface unit)".to_string(),
        ]
    );
}

/// A partition file named after the partition — `m:part.cppm` — is found too.
///
/// Both spellings are in use: some projects write `m-part.cppm`, others keep the colon out of the file name
/// entirely. Nothing in the language says which, so both are tried, and a candidate is confirmed by parsing
/// it rather than trusted.
#[test]
fn a_partition_resolves_under_either_file_naming() {
    for layout in ["m-part.cppm", "m.part.cppm"] {
        let files = MemoryFiles::new()
            .with_file("m.cppm", "export module m;\nimport :part;\n")
            .with_file(layout, "export module m:part;\n");

        let (graph, interner) = scan(&files, "m.cppm");

        assert_eq!(
            outcome_of(&graph, "m.cppm", &interner),
            format!("resolved to {layout}"),
            "layout {layout:?}"
        );
    }
}

/// An implementation unit for a partition is **not** what a partition import resolves to.
///
/// `import :part;` asks for the partition's interface, because that is where its exported names are declared.
/// Resolving to the implementation unit would find a file that does not export what the importer is asking
/// for — the same class of mistake as resolving a name to the wrong unit of a module.
#[test]
fn a_partition_import_resolves_to_the_interface_not_the_implementation() {
    let files = MemoryFiles::new()
        .with_file("m.cppm", "export module m;\nimport :part;\n")
        .with_file("m-part.cppm", "export module m:part;\nexport int f();\n")
        .with_file("m-part-impl.cpp", "module m:part;\nint g();\n");

    let (graph, interner) = scan(&files, "m.cppm");

    assert_eq!(
        outcome_of(&graph, "m.cppm", &interner),
        "resolved to m-part.cppm",
        "the interface unit"
    );

    // The implementation unit is only in the graph if something read it, and nothing here does.
    assert!(
        !analysed(&graph, &interner).contains(&"m-part-impl.cpp".to_string()),
        "the implementation unit was not pulled in: {:?}",
        analysed(&graph, &interner)
    );
}

/// **A primary import never resolves to an implementation unit**, even when the file is named like the module.
#[test]
fn a_primary_import_does_not_resolve_to_an_implementation_unit() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import m;\n")
        .with_file("m.cppm", "module m;\nint f();\n");

    let (graph, interner) = scan(&files, "main.cpp");
    let edge = imports_of(&graph, &interner, "main.cpp")[0].clone();

    assert_eq!(
        edge.outcome,
        ImportOutcome::NotAnInterface {
            name: "m".into(),
            tried: std::path::PathBuf::from("m.cppm"),
            unit: ModuleUnit::ImplementationUnit,
        }
    );
    assert!(!edge.outcome.may_provide_names());
}

/// **A partition import never resolves to its implementation unit either.**
#[test]
fn a_partition_import_does_not_resolve_to_an_implementation_unit() {
    let files = MemoryFiles::new()
        .with_file("m.cppm", "export module m;\nimport :part;\n")
        .with_file("m-part.cppm", "module m:part;\nint f();\n");

    let (graph, interner) = scan(&files, "m.cppm");
    let edge = imports_of(&graph, &interner, "m.cppm")[0].clone();

    assert_eq!(
        edge.outcome,
        ImportOutcome::NotAnInterface {
            name: "m:part".into(),
            tried: std::path::PathBuf::from("m-part.cppm"),
            unit: ModuleUnit::PartitionImplementationUnit,
        }
    );
    assert!(!edge.outcome.may_provide_names());
}

// ============================================================================
// The reverse edges
// ============================================================================

/// A change to a module interface unit names exactly the files that import it.
///
/// The reverse edge is what the whole graph exists for: without it, a change to `shared.cppm` means
/// discarding every analysis in the project, which is the same as having no cache.
#[test]
fn importers_of_is_the_reverse_edge() {
    let files = MemoryFiles::new()
        .with_file("one.cpp", "import shared;\n")
        .with_file("two.cpp", "import shared;\n")
        .with_file("three.cpp", "int x;\n")
        .with_file("shared.cppm", "export module shared;\nexport int f();\n");

    let mut interner = PathInterner::new(false);
    let mut graphs = Vec::new();

    for unit in ["one.cpp", "two.cpp", "three.cpp"] {
        let source = files.read(Path::new(unit)).expect("the unit");
        let tree = parse_with_directives(&source, ParserConfig::default());
        graphs.push(scan_imports(
            &tree,
            Path::new(unit),
            &files,
            &CompilerConfig::new(),
            &mut interner,
        ));
    }

    // One interner across the scans, which is what makes the three graphs agree on which file `shared.cppm`
    // is: a `FileId` is only an identity if the table that minted it is shared.
    let shared = interner.get(Path::new("shared.cppm")).expect("shared.cppm");

    let affected: std::collections::HashSet<String> = graphs
        .iter()
        .flat_map(|graph| graph.importers_of(shared))
        .filter_map(|file| interner.path(file))
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .collect();

    assert_eq!(
        affected,
        ["one.cpp", "two.cpp"]
            .into_iter()
            .map(String::from)
            .collect(),
        "the third file does not import it"
    );
}

/// `dependents_of` reaches the importers of importers, which is what a cache invalidation needs.
#[test]
fn dependents_of_follows_the_chain() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import a;\n")
        .with_file("a.cppm", "export module a;\nimport b;\n")
        .with_file("b.cppm", "export module b;\nimport c;\n")
        .with_file("c.cppm", "export module c;\n");

    let (graph, interner) = scan(&files, "main.cpp");

    let c = interner.get(Path::new("c.cppm")).expect("c.cppm");
    let mut affected: Vec<String> = graph
        .dependents_of(c)
        .iter()
        .filter_map(|file| interner.path(*file))
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .collect();
    affected.sort();

    assert_eq!(
        affected,
        vec!["a.cppm", "b.cppm", "main.cpp"],
        "everything above c, transitively"
    );
}

/// A root has no importers, and the query is empty rather than wrong.
///
/// The distinction the name is about: a root *does* import things — that is what makes it a root of this
/// graph — but nothing imports *it*, so the reverse query is empty. Conflating the two directions would make
/// a cache invalidation either discard the root or miss everything below it.
#[test]
fn a_root_has_no_importers() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import m;\n")
        .with_file("m.cppm", "export module m;\n");

    let (graph, interner) = scan(&files, "main.cpp");
    let main = interner.get(Path::new("main.cpp")).expect("main.cpp");

    assert_eq!(
        graph.imports_of(main).count(),
        1,
        "the root is where the dependency starts"
    );
    assert!(graph.importers_of(main).is_empty(), "nothing imports it");
    assert!(graph.dependents_of(main).is_empty());
}

/// A file with no imports at all has an empty forward query, which is the other direction of the same
/// question and worth pinning separately.
#[test]
fn a_file_with_no_imports_has_no_needs() {
    let files = MemoryFiles::new().with_file("main.cpp", "#include <vector>\nint main() {}\n");

    let (graph, interner) = scan(&files, "main.cpp");
    let main = interner.get(Path::new("main.cpp")).expect("main.cpp");

    assert!(graph.imports_of(main).next().is_none());
    assert!(graph.needs_of(main).is_empty());
}

// ============================================================================
// Failure: unresolved is not absent
// ============================================================================

/// A module nothing declares is reported as **unknown**, not as empty or missing.
///
/// `import std;` is the case that makes this matter. Almost no project has a file declaring `std` — it is a
/// prebuilt BMI — so an analysis that treated an unresolved import as "this module has no names" would
/// report every `std::` name as undefined. The outcome says "I could not find it", and
/// `may_provide_names` is false because the names are *unknown*, which is what stops a consumer from
/// concluding they do not exist.
#[test]
fn an_unknown_module_is_unknown_rather_than_absent() {
    let files = MemoryFiles::new().with_file("main.cpp", "import std;\n");

    let (graph, interner) = scan(&files, "main.cpp");

    assert_eq!(
        imports_of(&graph, &interner, "main.cpp")[0].outcome,
        ImportOutcome::UnknownModule { name: "std".into() }
    );

    let unresolved = graph.unresolved_imports();
    assert_eq!(unresolved.len(), 1);
    assert!(
        !unresolved[0].outcome.may_provide_names(),
        "the names are unknown, so nothing may be concluded about them"
    );
    assert!(
        unresolved[0]
            .outcome
            .describe()
            .contains("no file in this project"),
        "and the message says what was actually established: {}",
        unresolved[0].outcome.describe()
    );
}

/// **The standard module is a *source file*, and each toolchain ships it somewhere of its own.** `import std;` has
/// no file in the project behind it, so the only way an analysis can read the module is to know where the library
/// puts it: GCC under `bits/`, MSVC beside the include directory, libc++ under the prefix's `share/`.
///
/// All three layouts are tried for **both** standard-module names and in every directory the scan already searches,
/// so a project on any of them resolves `import std;` and `import std.compat;` to the unit its compiler reads — which
/// is the whole point: the exported names come from that file, not from a guess.
#[test]
fn the_standard_module_is_found_wherever_the_toolchain_ships_it() {
    let resolves = |files: MemoryFiles, include: &str, module: &str| {
        let mut config = CompilerConfig::new();
        config.include_paths = vec![IncludePath::system(include)];
        let source = format!("import {module};\n");
        let files = files.with_file("main.cpp", source.as_str());
        let (graph, interner) = scan_with(&files, "main.cpp", &config);
        let outcome = imports_of(&graph, &interner, "main.cpp")[0].outcome.clone();
        assert!(
            matches!(outcome, ImportOutcome::Resolved(_)),
            "`import {module};` did not resolve: {}",
            outcome.describe()
        );
    };

    for module in ["std", "std.compat"] {
        // GCC 14+ (MinGW among them): `<include>/bits/std.cc`, a module unit spelled unlike any other.
        resolves(
            MemoryFiles::new().with_file(
                format!("/gcc/include/bits/{module}.cc"),
                format!("module;\n#include <bits/stdc++.h>\nexport module {module};\n"),
            ),
            "/gcc/include",
            module,
        );

        // MSVC: `<VC>/Tools/MSVC/<version>/modules/std.ixx`, beside the include directory rather than inside it.
        resolves(
            MemoryFiles::new().with_file(
                format!("/vc/modules/{module}.ixx"),
                format!("export module {module};\n#include <vector>\n"),
            ),
            "/vc/include",
            module,
        );

        // libc++ (Clang), installed: the module source is under the prefix's `share/`, while the include path is
        // `<prefix>/include/c++/v1` — three levels down, which is what the relative hops in the table are for.
        resolves(
            MemoryFiles::new().with_file(
                format!("/llvm/share/libc++/v1/{module}.cppm"),
                format!("module;\n#include <vector>\nexport module {module};\n"),
            ),
            "/llvm/include/c++/v1",
            module,
        );
    }
}

/// **libc++ writes down where its modules are**, and a manifest beats a directory guess: `libc++.modules.json` names
/// each module and the file that is its interface unit — including a file the directory templates would never try. Two
/// shapes are read, because which one a version uses is not something to guess at: a path beside the manifest
/// (`"path": "std_module.cppm"`) and one written from the prefix (`"path": "../../../custom/std.cppm"`).
#[test]
fn a_libcxx_manifest_names_the_module_file() {
    let resolves = |manifest: &str, path: &str| {
        let files = MemoryFiles::new()
            .with_file("main.cpp", "import std;\n")
            .with_file("/llvm/share/libc++/v1/libc++.modules.json", manifest)
            .with_file(path, "module;\n#include <vector>\nexport module std;\n");
        let mut config = CompilerConfig::new();
        config.include_paths = vec![IncludePath::system("/llvm/include/c++/v1")];
        let (graph, interner) = scan_with(&files, "main.cpp", &config);
        let outcome = imports_of(&graph, &interner, "main.cpp")[0].outcome.clone();
        assert!(
            matches!(outcome, ImportOutcome::Resolved(_)),
            "`import std;` did not resolve: {}",
            outcome.describe()
        );
    };

    // A file beside the manifest, under a name no convention would propose.
    resolves(
        r#"{"version": 1, "modules": [{"name": "std", "is_stdlib": true, "path": "std_module.cppm"}]}"#,
        "/llvm/share/libc++/v1/std_module.cppm",
    );
    // A file somewhere else, named relative to the prefix.
    resolves(
        r#"{"version": 1, "modules": [{"name": "std.compat", "path": "std.compat.cppm"}, {"name": "std", "path": "../../../custom/std.cppm"}]}"#,
        "/llvm/custom/std.cppm",
    );
}

/// **Every module a manifest lists is found, not only the two standard names.** A library may ship modules of its
/// own beside `std`, and a manifest is a statement about *its* library rather than about the standard — so the name
/// is looked up in the manifest whatever it is, and `import mylib;` resolves to the `mylib.cppm` the manifest names.
#[test]
fn a_manifest_is_consulted_for_any_module_it_lists() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import mylib;
")
        .with_file(
            "/llvm/share/libc++/v1/libc++.modules.json",
            r#"{"version": 1, "modules": [{"name": "std", "path": "std.cppm"}, {"name": "mylib", "is_stdlib": true, "path": "mylib.cppm"}]}"#,
        )
        .with_file(
            "/llvm/share/libc++/v1/mylib.cppm",
            "module;\n#include <vector>\nexport module mylib;\n",
        );
    let mut config = CompilerConfig::new();
    config.include_paths = vec![IncludePath::system("/llvm/include/c++/v1")];
    let (graph, interner) = scan_with(&files, "main.cpp", &config);
    let outcome = imports_of(&graph, &interner, "main.cpp")[0].outcome.clone();
    assert!(
        matches!(outcome, ImportOutcome::Resolved(_)),
        "`import mylib;` did not resolve: {}",
        outcome.describe()
    );
}

/// A file that exists under the conventional name but declares a different module is a **mismatch**, not a
/// resolution./// This is the failure that looks like success. `import m;` finds `m.cppm`, so a resolver that stopped at
/// "the file exists" would record a resolved edge and then attribute whatever `m.cppm` actually declares to
/// module `m` — a wrong answer produced by the very check that was supposed to prevent it.
#[test]
fn a_file_that_declares_something_else_is_a_mismatch() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import m;\n")
        .with_file("m.cppm", "export module other;\n");

    let (graph, interner) = scan(&files, "main.cpp");
    let edge = imports_of(&graph, &interner, "main.cpp")[0];
    let edge = edge.clone();

    assert_eq!(
        edge.outcome,
        ImportOutcome::NotDeclaredHere {
            name: "m".into(),
            tried: std::path::PathBuf::from("m.cppm"),
        }
    );
    assert!(!edge.outcome.may_provide_names());
    assert!(
        edge.outcome.describe().contains("does not declare"),
        "{}",
        edge.outcome.describe()
    );
}

/// A partition that the module does not declare is reported against the module, not as a missing module.
///
/// `import :part;` from inside `m` asks about `m`'s own partitions, so "no partition `:part` in `m`" is a
/// different statement from "no module `part`" — and the two lead to different fixes. Treating the partition
/// as a module is the mistake this pins.
#[test]
fn a_missing_partition_is_reported_against_its_module() {
    let files = MemoryFiles::new().with_file("m.cppm", "export module m;\nimport :missing;\n");

    let (graph, interner) = scan(&files, "m.cppm");
    let edge = imports_of(&graph, &interner, "m.cppm")[0].clone();

    assert_eq!(
        edge.outcome,
        ImportOutcome::UnknownPartition {
            module: "m".into(),
            partition: "missing".into(),
        }
    );
    assert!(
        edge.outcome.describe().contains("declares no partition"),
        "{}",
        edge.outcome.describe()
    );
}

/// A partition import in a file with no module at all cannot be resolved, and says so.
///
/// `import :part;` means "a partition of *my* module", so there is nothing to look it up against in a plain
/// translation unit. The alternative — guessing a module name — would produce a resolution to a module the
/// user never mentioned.
#[test]
fn a_partition_import_without_a_module_is_reported() {
    let files = MemoryFiles::new().with_file("main.cpp", "import :part;\n");

    let (graph, interner) = scan(&files, "main.cpp");
    let edge = imports_of(&graph, &interner, "main.cpp")[0].clone();

    assert_eq!(edge.outcome, ImportOutcome::NoModuleToPartition);
    assert!(!edge.outcome.may_provide_names());
}

/// A header unit is resolved with the include search order, and its failure says what was actually wrong.
///
/// A header unit *is* a header, so reusing the include resolver is not a shortcut — a second implementation
/// of "which `vector` did you mean" would be free to disagree with the compiler's.
///
/// The angle failure here has **nowhere to search**, because no include paths are configured, and the message
/// says so rather than "cannot find vector". The distinction is the actionable part: one means "configure
/// your build", the other means "install the library", and a user cannot tell which from the file.
#[test]
fn a_header_unit_uses_the_include_search_order() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import \"local.h\";\nimport <vector>;\n")
        .with_file("local.h", "int x;\n");

    let (graph, interner) = scan(&files, "main.cpp");
    let edges = imports_of(&graph, &interner, "main.cpp");

    assert_eq!(
        edges[0].outcome,
        ImportOutcome::Resolved(interner.get(Path::new("local.h")).unwrap()),
        "the quoted form found the project header"
    );

    match &edges[1].outcome {
        ImportOutcome::UnknownHeaderUnit { name, searched } => {
            assert_eq!(&**name, "vector");
            assert!(
                searched.is_empty(),
                "an angle import with no include paths has nowhere to look: {searched:?}"
            );
            assert!(
                edges[1]
                    .outcome
                    .describe()
                    .contains("no include directories are configured"),
                "and the message says that rather than blaming the header: {}",
                edges[1].outcome.describe()
            );
        }
        other => panic!("expected an unresolvable header unit, got {other:?}"),
    }
}

/// A partition file that declares the **wrong** partition is a mismatch, not a resolution.
///
/// The same failure as a module name mismatch, one level down: `import :part;` finds `m-part.cppm` by the
/// naming convention, and that file declares `m:other`. Recording a resolved edge would attribute `other`'s
/// exports to `:part`, so the mismatch is reported and the file that was tried is kept for the message.
#[test]
fn a_partition_file_declaring_another_partition_is_a_mismatch() {
    let files = MemoryFiles::new()
        .with_file("m.cppm", "export module m;\nimport :part;\n")
        .with_file("m-part.cppm", "export module m:other;\n");

    let (graph, interner) = scan(&files, "m.cppm");
    let edge = imports_of(&graph, &interner, "m.cppm")[0].clone();

    assert_eq!(
        edge.outcome,
        ImportOutcome::PartitionMismatch {
            module: "m".into(),
            partition: "part".into(),
            tried: std::path::PathBuf::from("m-part.cppm"),
        }
    );
    assert!(!edge.outcome.may_provide_names());
    assert!(
        edge.outcome.describe().contains("is not partition"),
        "{}",
        edge.outcome.describe()
    );
}

/// A partition file that declares no partition at all is also a mismatch.
///
/// `m-part.cppm` declaring plain `module m;` is the mistake a copy-paste makes, and it is the same shape as
/// the case above from the resolver's point of view — which is why one check covers both, and why the state
/// is "not the partition I asked for" rather than "not a partition".
#[test]
fn a_partition_file_without_a_partition_is_a_mismatch() {
    let files = MemoryFiles::new()
        .with_file("m.cppm", "export module m;\nimport :part;\n")
        .with_file("m-part.cppm", "export module m;\n");

    let (graph, interner) = scan(&files, "m.cppm");
    let edge = imports_of(&graph, &interner, "m.cppm")[0].clone();

    assert!(
        matches!(edge.outcome, ImportOutcome::PartitionMismatch { .. }),
        "{:?}",
        edge.outcome
    );
}

/// A header unit found along a configured include path resolves, which is how a standard library supplied as
/// header units reaches a project.
#[test]
fn a_header_unit_resolves_along_an_include_path() {
    let files = MemoryFiles::new()
        .with_file("src/main.cpp", "#include \"local.h\"\nimport <vector>;\n")
        .with_file("include/vector", "int v;\n");

    let config = CompilerConfig::new().with_include_path("include");
    let (graph, interner) = scan_with(&files, "src/main.cpp", &config);
    let edges = imports_of(&graph, &interner, "src/main.cpp");

    assert_eq!(
        edges[0].outcome,
        ImportOutcome::Resolved(interner.get(Path::new("include/vector")).unwrap()),
        "the angle form searched the configured path"
    );
}

/// A module shipped only as a prebuilt BMI — no source anywhere — is the unknown case in its purest form.
///
/// The BMI exists on the build machine and the analysis has no source for it, so the names it exports are
/// *unknown*: reporting them as absent would flag every `std::` use as an error, and reporting the import as
/// resolved would fabricate a file that does not exist. The analysis says neither.
///
/// The test spells out the distinction a consumer keys on: `may_provide_names` is false because nothing is
/// known, which is a different thing from the names being known to be missing.
#[test]
fn a_module_available_only_as_a_bmi_is_unknown() {
    // A configured project: include paths that exist, a module that is not source here. Nothing in `files`
    // declares any of these modules, which is exactly the situation on a real machine.
    let files = MemoryFiles::new()
        .with_file(
            "main.cpp",
            "import std.compat;\nimport <vector>;\nimport third_party.lib;\nint main() {}\n",
        )
        .with_file("include/vector", "int v;\n");

    let config = CompilerConfig::new().with_include_path("include");
    let (graph, interner) = scan_with(&files, "main.cpp", &config);
    let edges = imports_of(&graph, &interner, "main.cpp");

    // A named module with no source: unknown. **`std.compat` rather than `std`**, because a compiler that ships a
    // standard module ships its *source* (`<VC>/Tools/MSVC/<version>/modules/std.ixx`), so `import std;` resolves on
    // a machine with that toolchain installed and this test would then be assert about the machine — see
    // `a_module_whose_interface_unit_is_outside_the_project_is_read_in` for that case, and why it is the good one.
    assert_eq!(
        edges[0].outcome,
        ImportOutcome::UnknownModule {
            name: "std.compat".into()
        }
    );

    // `<vector>` resolved to the header that *is* here — a header unit is built from a header, so having the
    // header is enough, and this is the case that shows resolution working normally beside the unknown one.
    assert!(
        edges[1].outcome.is_resolved(),
        "the header unit resolved: {:?}",
        edges[1].outcome
    );

    // A third-party module with no source either: the same unknown, not a fabricated resolution.
    assert_eq!(
        edges[2].outcome,
        ImportOutcome::UnknownModule {
            name: "third_party.lib".into()
        }
    );

    // Every unresolved outcome refuses to say the names are absent, and every message says what was
    // established instead.
    for edge in graph.unresolved_imports() {
        assert!(
            !edge.outcome.may_provide_names(),
            "nothing may be concluded about names from an unresolved import"
        );
        assert!(
            !edge.outcome.describe().is_empty(),
            "and the outcome can explain itself"
        );
    }
}

/// An unresolved module contributes nothing to `needs_of`, so a build-order query is not given a phantom
/// dependency.
#[test]
fn an_unresolved_import_is_not_a_dependency() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import present;\nimport absent;\n")
        .with_file("present.cppm", "export module present;\n");

    let (graph, interner) = scan(&files, "main.cpp");
    let main = interner.get(Path::new("main.cpp")).expect("main.cpp");

    let needs: Vec<String> = graph
        .needs_of(main)
        .iter()
        .filter_map(|file| interner.path(*file))
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .collect();

    assert_eq!(
        needs,
        vec!["present.cppm"],
        "only what resolved is a dependency"
    );

    // Both imports are recorded, though — the unresolved one is information, not noise.
    assert_eq!(graph.imports_of(main).count(), 2);
    assert_eq!(graph.unresolved_imports().len(), 1);
}

/// A `.h` file cannot accidentally resolve a module import.
///
/// The candidate search tries several extensions, and a header is not a module unit even when its name
/// matches — so `import util;` must not resolve to `util.h` just because the file is there. Resolving to it
/// would report an import as satisfied by a file that declares no module at all.
#[test]
fn a_header_is_not_a_module() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import util;\n")
        .with_file("util.h", "int helper();\n");

    let (graph, interner) = scan(&files, "main.cpp");
    let edge = imports_of(&graph, &interner, "main.cpp")[0].clone();

    assert!(
        !edge.outcome.is_resolved(),
        "a header is not a module unit: {:?}",
        edge.outcome
    );
    assert!(!analysed(&graph, &interner).contains(&"util.h".to_string()));
}

// ============================================================================
// Cycles, limits, and robustness
// ============================================================================

/// A module cycle terminates, and the edges that make it up are still recorded.
///
/// No `import` cycle is valid C++20, but an editor parses files mid-edit and a project may be broken — and a
/// scan that did not terminate on one would hang the editor. The edges stay because the dependency is real:
/// a consumer that knows about the cycle can report it, one that was not told cannot.
#[test]
fn an_import_cycle_terminates_and_is_recorded() {
    let files = MemoryFiles::new()
        .with_file("a.cppm", "export module a;\nimport b;\n")
        .with_file("b.cppm", "export module b;\nimport a;\n");

    let (graph, interner) = scan(&files, "a.cppm");

    assert_eq!(analysed(&graph, &interner), vec!["a.cppm", "b.cppm"]);
    assert_eq!(graph.edges.len(), 2, "both edges: {:?}", graph.edges);
    assert!(
        graph.edges.iter().all(|edge| edge.outcome.is_resolved()),
        "both resolved — it is the layout that is cyclic, not the resolution"
    );
}

/// A module that imports itself terminates.
#[test]
fn a_self_import_terminates() {
    let files = MemoryFiles::new().with_file("a.cppm", "export module a;\nimport a;\n");

    let (graph, _) = scan(&files, "a.cppm");

    assert_eq!(graph.analysed.len(), 1);
    assert_eq!(graph.edges.len(), 1);
}

/// A diamond is read once, and its own imports are recorded once.
///
/// Without the visited set, `main → a → shared` and `main → b → shared` would duplicate every edge below
/// `shared`, and a consumer counting or walking dependencies would see each twice.
#[test]
fn a_diamond_reads_the_shared_module_once() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import a;\nimport b;\n")
        .with_file("a.cppm", "export module a;\nimport shared;\n")
        .with_file("b.cppm", "export module b;\nimport shared;\n")
        .with_file("shared.cppm", "export module shared;\n");

    let (graph, interner) = scan(&files, "main.cpp");

    let shared_count = analysed(&graph, &interner)
        .iter()
        .filter(|path| *path == "shared.cppm")
        .count();

    assert_eq!(
        shared_count,
        1,
        "read once: {:?}",
        analysed(&graph, &interner)
    );
    assert_eq!(graph.units.len(), 3, "one unit each: {:?}", graph.units);
}

/// A chain deeper than the limit stops rather than running away.
#[test]
fn a_chain_deeper_than_the_limit_stops() {
    let mut files = MemoryFiles::new().with_file("m0.cppm", "export module m0;\nimport m1;\n");

    for depth in 1..MAX_IMPORT_DEPTH + 5 {
        files.insert(
            format!("m{depth}.cppm"),
            format!("export module m{depth};\nimport m{};\n", depth + 1),
        );
    }

    let (graph, _) = scan(&files, "m0.cppm");

    assert!(
        graph.analysed.len() <= MAX_IMPORT_DEPTH + 2,
        "the scan stopped: {} files",
        graph.analysed.len()
    );
}

/// Whatever the tree of files, the scan terminates without panicking.
#[test]
fn the_scan_never_panics() {
    let cases: Vec<MemoryFiles> = vec![
        MemoryFiles::new(),
        MemoryFiles::new().with_file("a.cppm", ""),
        MemoryFiles::new().with_file("a.cppm", "export module a;\nimport a;\n"),
        MemoryFiles::new()
            .with_file("a.cppm", "export module a;\nimport b;\n")
            .with_file("b.cppm", "export module b;\nimport c;\n")
            .with_file("c.cppm", "export module c;\nimport a;\n"),
        MemoryFiles::new().with_file("a.cppm", "export module a;\nimport ;\n"),
        MemoryFiles::new().with_file("a.cppm", "export module ;\n"),
        MemoryFiles::new().with_file("a.cppm", "import;\nimport\n"),
        MemoryFiles::new().with_file("a.cppm", "export module a;\nimport :;\n"),
        MemoryFiles::new().with_file("a.cppm", "module : private;\n"),
        MemoryFiles::new().with_file("a.cppm", "export module a;\nimport m.b.c.d.e.f;\n"),
        MemoryFiles::new().with_file("a.cppm", "export module a;\nimport <;\n"),
        MemoryFiles::new().with_file("a.cppm", "export module a;\nimport \"unterminated\n"),
        MemoryFiles::new().with_file("a.cppm", "export module a;\nimport \u{1F600};\n"),
    ];

    for files in cases {
        let mut interner = PathInterner::new(false);
        let source = files.read(Path::new("a.cppm")).unwrap_or_default();
        let tree = parse_with_directives(&source, ParserConfig::default());

        let graph = scan_imports(
            &tree,
            Path::new("a.cppm"),
            &files,
            &CompilerConfig::new(),
            &mut interner,
        );

        // Touch the queries, so the closure is part of what is tested rather than elided.
        for file in graph.analysed.clone() {
            let _ = graph.importers_of(file);
            let _ = graph.dependents_of(file);
            let _ = graph.needs_of(file);
            let _ = graph.imports_of(file);
        }
        let _ = graph.unresolved_imports();
        let _ = graph.interface_unit("a");
        let _ = graph.partition_unit("a", "b");
        let _ = graph.units_of("a");
    }
}

/// A file with no module declaration is a plain translation unit, and the scan says so rather than inventing
/// a unit for it.
#[test]
fn a_plain_translation_unit_has_no_unit() {
    let files = MemoryFiles::new().with_file("main.cpp", "#include <vector>\nint main() {}\n");

    let (graph, interner) = scan(&files, "main.cpp");
    let main = interner.get(Path::new("main.cpp")).expect("main.cpp");

    assert!(graph.units.is_empty(), "{:?}", graph.units);
    assert!(graph.unit_of(main).is_none());
    assert!(graph.edges.is_empty());
}

// ============================================================================
// The difference from `#include`
// ============================================================================

/// An [`ImportEdge`] carries a target, a resolution, and where it was written — and **nowhere to put a macro
/// environment**.
///
/// The structural half of "an import is not textual inclusion", and the half that cannot regress quietly. The
/// behavioural half — that a module unit's macros are its own, and that the include walk does thread macros
/// where this does not — is in `module_semantics.rs`, where the two mechanisms are contrasted on the same
/// pair of files.
///
/// This test exists because the tempting change is to *add* a field: a `macros` on the edge, threaded like
/// [`FileGraph`]'s. Doing so would decide the imported module's conditions against macros no compiler ever
/// used. Destructuring the struct exhaustively means an added field fails to compile here, which turns a
/// design mistake into a test failure at the moment it is made.
#[test]
fn an_import_edge_has_no_macro_environment() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "#define FROM_MAIN 1\nimport body;\n")
        .with_file("body.cppm", "export module body;\n");

    let (modules, interner) = scan(&files, "main.cpp");
    let edge = modules
        .imports_of(interner.get(Path::new("main.cpp")).expect("main.cpp"))
        .next()
        .expect("the import");

    assert!(edge.outcome.is_resolved(), "{:?}", edge.outcome);

    let ImportEdge {
        from: _,
        from_module: _,
        target: _,
        is_reexport: _,
        outcome: _,
        range: _,
    } = edge;

    // The module is read — the scan follows imports transitively, which is how a module reached only through
    // another module ends up in the graph. What it is not read *as* is text: nothing from `main.cpp` is in
    // force inside it, so reading it cannot change what its conditions mean.
    assert!(
        analysed(&modules, &interner).contains(&"body.cppm".to_string()),
        "a resolved import is followed: {:?}",
        analysed(&modules, &interner)
    );
}

/// A re-export is recorded as such, because it changes what the module's own interface contains.
#[test]
fn a_re_export_is_recorded() {
    let files = MemoryFiles::new()
        .with_file(
            "m.cppm",
            "export module m;\nexport import other;\nimport plain;\n",
        )
        .with_file("other.cppm", "export module other;\n")
        .with_file("plain.cppm", "export module plain;\n");

    let (graph, interner) = scan(&files, "m.cppm");
    let edges = imports_of(&graph, &interner, "m.cppm");

    assert_eq!(edges.len(), 2);
    assert!(edges[0].is_reexport, "`export import other;`");
    assert!(!edges[1].is_reexport, "plain `import plain;`");

    assert_eq!(
        edges[0].target,
        ImportTarget::Module("other".into()),
        "and the target is still recorded"
    );
}

/// Two scans of the same project give the same answer, which is what makes a cached result usable.
#[test]
fn the_scan_is_deterministic() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import a;\nimport b;\nimport missing;\n")
        .with_file("a.cppm", "export module a;\nimport shared;\n")
        .with_file("b.cppm", "export module b;\nimport shared;\n")
        .with_file("shared.cppm", "export module shared;\n");

    let (first, interner) = scan(&files, "main.cpp");
    let (second, _) = scan(&files, "main.cpp");

    assert_eq!(
        analysed(&first, &interner),
        analysed(&second, &interner),
        "the same files in the same order"
    );
    assert_eq!(
        first.edges.len(),
        second.edges.len(),
        "and the same number of edges"
    );
    assert_eq!(
        first
            .units
            .iter()
            .map(|u| u.qualified_name())
            .collect::<Vec<_>>(),
        second
            .units
            .iter()
            .map(|u| u.qualified_name())
            .collect::<Vec<_>>()
    );
}

/// The unit entry reports the kind a consumer has to branch on, and only the primary interface unit answers
/// a named import.
#[test]
fn interface_units_are_found_by_module_name() {
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import m;\nimport m.part;\n")
        .with_file("m.cppm", "export module m;\nimport :part;\n")
        .with_file("m-impl.cpp", "module m;\nint x;\n")
        .with_file("m-part.cppm", "export module m:part;\n");

    let (graph, interner) = scan(&files, "main.cpp");

    let interface = graph.interface_unit("m").expect("an interface unit");
    assert_eq!(interface.unit, ModuleUnit::InterfaceUnit);
    assert_eq!(
        interface.path.to_string_lossy().replace('\\', "/"),
        "m.cppm",
        "the implementation unit is not the one importers see"
    );

    let all: Vec<String> = graph
        .units_of("m")
        .iter()
        .map(|unit| unit.qualified_name())
        .collect();

    assert!(
        all.contains(&"m:part".to_string()),
        "the partition belongs to `m`: {all:?}"
    );

    // `import m.part;` is a *module* named `m.part`, not the partition `:part` — the dotted name and the
    // partition are different things, and this is the case where conflating them would silently resolve an
    // import to a file the importer never asked for.
    assert!(
        graph
            .edges
            .iter()
            .any(|edge| edge.target == ImportTarget::Module("m.part".into())
                && !edge.outcome.is_resolved()),
        "a dotted name is not a partition: {:?}",
        graph.edges
    );
    let _ = interner;
}

/// **A module's names are found through the interface unit's own directory**, not through whatever directory the
/// analysis happens to be running in.
///
/// Measured on the fixture in `tests/fixtures/modules` (a real C++20 module project, built by
/// `target/build_modules.bat`): `import mathlib;` in `main.cpp` beside `mathlib.ixx` answered "no file in this
/// project declares module `mathlib`" — the naming convention had proposed `mathlib.ixx`, and that spelling was
/// read as a relative path against the *process's* directory. The importing file's directory is joined here, and
/// this test is the shape of that mistake: files named relative to `main.cpp`.
#[test]
fn a_module_beside_the_importing_file_is_found_from_that_file() {
    let files = MemoryFiles::new()
        .with_file("src/main.cpp", "import mathlib;\n")
        .with_file(
            "src/mathlib.ixx",
            "export module mathlib;\nexport int add(int, int);\n",
        );

    let (graph, _interner) = scan(&files, "src/main.cpp");

    let interface = graph
        .interface_unit("mathlib")
        .expect("`mathlib.ixx` is beside the file that imports it");
    assert_eq!(
        interface.path.to_string_lossy().replace('\\', "/"),
        "src/mathlib.ixx",
        "and it was found *there* rather than relative to the process"
    );
}

/// **A header unit is a header**, so the names in it are visible to the file that imports it — `import <vector>;`
/// and `import "local.h";` alike, because the search that finds the header is the include search and the
/// declarations are the header's own.
///
/// The fixture this comes from is `tests/fixtures/modules/header_units.cpp`, built and run by
/// `target/build_header_units.bat` (it prints `42`): both spellings, a quoted header beside the importing file and
/// `<iostream>` from the include path.
#[test]
fn a_header_unit_makes_the_headers_declarations_visible() {
    use cpp_code_analysis::{DiskFiles, Known, OpenDocuments, Session, SessionFiles, WatchFilter};

    let memory = MemoryFiles::new()
        .with_file(
            "local_math.h",
            "#pragma once\ninline int twice(int value) { return value * 2; }\n",
        )
        .with_file(
            "main.cpp",
            "import \"local_math.h\";\nint f() { return twice(21); }\n",
        );

    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("local_math.h"),
        std::path::PathBuf::from("main.cpp"),
    ]);
    session.index_everything();

    let found = session.index().definition("twice", Path::new("main.cpp"));

    assert!(
        matches!(found, Known::Yes(_)),
        "`main.cpp` imports the header as a unit, so `twice` is in view: {found:?}"
    );

    let _ = DiskFiles;
}

/// **A declaration that is not exported is not visible to an importer** — the rule the module fixture caught: its
/// interface unit writes `export namespace mathlib { … }` and, outside it, `int hidden_helper(int);`, and offering
/// that second name to a file that says `import mathlib;` is offering something that does not compile.
///
/// The shape that made this subtle is in the grammar: `export int f();` puts the keyword **inside** the declaration
/// and `export namespace n { … }` puts it **beside** the namespace, so a reader that only looked for the first
/// spelling found no exported name at all in the fixture — measured, the completion went from one name too many to
/// none.
#[test]
fn only_exported_names_are_visible_through_an_import() {
    use cpp_code_analysis::{DiskFiles, Known, OpenDocuments, Session, SessionFiles, WatchFilter};

    let memory = MemoryFiles::new()
        .with_file(
            "mathlib.ixx",
            "export module mathlib;\n\
             export namespace mathlib { int add(int, int); }\n\
             namespace mathlib { int hidden_helper(int); }\n",
        )
        .with_file(
            "main.cpp",
            "import mathlib;\nint f() { return mathlib::add(1, 2); }\n",
        );

    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("mathlib.ixx"),
        std::path::PathBuf::from("main.cpp"),
    ]);
    session.index_everything();

    let exported = session
        .index()
        .definition("mathlib::add", Path::new("main.cpp"));
    assert!(
        matches!(exported, Known::Yes(_)),
        "`add` is inside an exported namespace: {exported:?}"
    );

    let hidden = session
        .index()
        .definition("mathlib::hidden_helper", Path::new("main.cpp"));
    assert!(
        !matches!(hidden, Known::Yes(_)),
        "`hidden_helper` is written outside every `export`, so an importer may not name it: {hidden:?}"
    );

    let _ = DiskFiles;
}

/// **A module whose interface unit is outside the project** — `import std;`, the C++23 spelling — is found through
/// the include paths' sibling `modules` directory, and once found it answers for the names it exports.
///
/// This is the shape MSVC ships: `import std;` is not in the project and not in an include path, it is
/// `<VC>/Tools/MSVC/<version>/modules/std.ixx` — **beside** the include directory — and the file it names is
/// `export module std;` followed by an `#include` of every standard header. So there is nothing exotic to read: the
/// declarations are in the headers, and a file the project never scanned is the only reason `std::string` used to
/// answer `None` from a file that says `import std;`.
///
/// The layout here is the machine's, not a convention invented for the test: `lib/include` is an include path,
/// `lib/modules/std.ixx` is its sibling, and the importing file is in neither directory.
#[test]
fn a_module_whose_interface_unit_is_outside_the_project_is_read_in() {
    use cpp_code_analysis::{DiskFiles, Known, OpenDocuments, Session, SessionFiles, WatchFilter};

    let files = MemoryFiles::new()
        .with_file(
            "lib/modules/std.ixx",
            "export module std;\n#include <string>\nexport namespace std { using std::string; }\n",
        )
        .with_file("lib/include/string", "namespace std { class string {}; }\n")
        .with_file("src/main.cpp", "import std;\nstd::string greeting;\n");

    let config = CompilerConfig::new().with_include_path("lib/include");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(".", providers, WatchFilter::new("."), config);
    session.add_project_files([std::path::PathBuf::from("src/main.cpp")]);
    session.index_everything();

    // Before the read: the import resolves to a file the index has never seen, so `std::string` is unknown. This is
    // the state the test exists to change, and asserting it first is what makes the second assertion mean something
    // — a `Yes` here would say the answer came from somewhere other than the module.
    let before = session
        .index()
        .definition("std::string", Path::new("src/main.cpp"));
    assert!(
        !matches!(before, Known::Yes(_)),
        "no summary of `lib/modules/std.ixx` exists yet, so nothing can answer for `std`: {before:?}"
    );

    let read_in = session.read_the_modules_a_file_imports(Path::new("src/main.cpp"));
    assert_eq!(
        read_in, 1,
        "one interface unit: `std.ixx`, and nothing else"
    );

    assert_eq!(
        session.index().interface_unit_of("std").as_deref(),
        Some("lib/modules/std.ixx"),
        "and the index now knows which file an `import std;` reaches"
    );

    let after = session
        .index()
        .definition("std::string", Path::new("src/main.cpp"));
    assert!(
        matches!(after, Known::Yes(_)),
        "`std::string` is exported by the interface unit, whose header declares it: {after:?}"
    );

    // Idempotent, and that is the property the request-driven design rests on: a query asks on every keystroke, and
    // the second ask must cost nothing rather than re-read the standard library.
    assert_eq!(
        session.read_the_modules_a_file_imports(Path::new("src/main.cpp")),
        0,
        "an interface unit already in the index is not read again"
    );

    let _ = DiskFiles;
}

/// **The module names are offered after `import`** — the completion the keyword had none of.
///
/// `import math;` names a file, and a name that is not a declaration is answered by no query the completion had: the
/// scope walk sees nothing, the index by name sees nothing (a module name is not a `DeclFact`), so the list after
/// `import ` was the names in scope — the reader's locals and every macro of every header — and the module's own
/// name had to be typed from memory.
///
/// Two sources, and neither parses: the index (`interface_unit_of`, exact) and the project's own `.cppm`/`.ixx`
/// files, which are named by the convention the resolver searches with. A `.cpp` is **not** one of them even though
/// it may declare a module: measured on `src/`, taking every interface-unit extension offered `main` for
/// `main.cpp` and `math` three times for a project with `math.cpp` and `math.cppm`.
#[test]
fn a_module_name_is_offered_after_import() {
    use cpp_code_analysis::file::coordinates::FileOffset;
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let text = "import \nimport sh\nint x = 0;\n";
    let files = MemoryFiles::new()
        .with_file("src/main.cpp", text)
        .with_file("src/math.cppm", "export module math;\n")
        .with_file("src/shapes.cppm", "export module shapes;\n")
        .with_file("src/math.cpp", "module math;\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session =
        Session::with_config(".", providers, WatchFilter::new("."), CompilerConfig::new());
    session.add_project_files([
        std::path::PathBuf::from("src/main.cpp"),
        std::path::PathBuf::from("src/math.cppm"),
        std::path::PathBuf::from("src/shapes.cppm"),
        std::path::PathBuf::from("src/math.cpp"),
    ]);
    session.index_everything();

    let view = session
        .view_of_the_rendering_now("src/main.cpp")
        .expect("the file is held");
    let cursor = text.find("import ").expect("the fixture writes it") + "import ".len();

    let offered = session.completions(&view, FileOffset::new(cursor));
    let labels: Vec<&str> = offered
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert!(
        labels.contains(&"math") && labels.contains(&"shapes"),
        "the two modules this project declares: {labels:?}"
    );
    assert!(
        !labels.contains(&"main"),
        "`main.cpp` is a source, not a module unit: {labels:?}"
    );
    assert_eq!(
        labels.iter().filter(|label| **label == "math").count(),
        1,
        "one row per name, however many files mention it: {labels:?}"
    );

    // **The partial word is a prefix, not a new question**: `import sh` narrows to `shapes`, and the range a client
    // replaces is the word the reader typed.
    let partial = text.find("import sh").expect("…") + "import sh".len();
    let narrowed = session.completions(&view, FileOffset::new(partial));
    let labels: Vec<&str> = narrowed
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(labels, ["shapes"], "the prefix filters the list");
    assert_eq!(
        narrowed.replace,
        SourceRange::new(partial - 2, 2),
        "and the client replaces the typed word"
    );
}

/// **`import std;` on GCC — the standard module is a source file in the include tree.**
///
/// A default GCC install ships no `std.gcm`, and the compiler is explicit about it:
///
/// ```text
/// $ c++ -std=c++23 -fmodules-ts -fsyntax-only std_module_demo.cpp
/// std: error: failed to read compiled module: No such file or directory
/// std: note: compiled module file is 'gcm.cache/std.gcm'
/// ```
///
/// What it *does* ship is the module's **interface unit as a source file**: `<include>/bits/std.cc`, 97 KB of
/// `module; #include <bits/stdc++.h> … export module std; export namespace std { … }`, with `bits/std.compat.cc`
/// beside it (verified on MinGW GCC 15.1). That is the file the module is built *from*, so it is the thing to
/// read: the analysis resolves `std` to it, reads it like any other interface unit, and the importing file gets
/// the exported names — no compiler run, no binary module file.
#[test]
fn the_standard_module_is_found_in_gcc_include_tree() {
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let std_cc = "module;\n\
                  #include <bits/stdc++.h>\n\
                  export module std;\n\
                  export namespace std {\n\
                  using size_t = unsigned long long;\n\
                  template <class T> class vector {};\n\
                  }\n";
    let files = MemoryFiles::new()
        .with_file("/inc/bits/std.cc", std_cc)
        .with_file("/inc/bits/stdc++.h", "namespace std { }\n")
        .with_file(
            "/p/std_demo.cpp",
            "import std;\nint main() { std::vector<int> words; return 0; }\n",
        );

    let mut config = CompilerConfig::new();
    config.include_paths = vec![IncludePath::system("/inc")];
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config("/p", providers, WatchFilter::new("/p"), config);
    session.add_project_files([std::path::PathBuf::from("/p/std_demo.cpp")]);
    session.index_everything();

    assert!(
        session.imports_a_module_that_is_not_read(Path::new("/p/std_demo.cpp")),
        "the module is not in the index yet — the state a request finds when it arrives first"
    );
    assert_eq!(
        session.read_the_modules_a_file_imports(Path::new("/p/std_demo.cpp")),
        1,
        "the request path resolves `std` and reads it in"
    );
    assert_eq!(
        session.index().interface_unit_of("std").as_deref(),
        Some("/inc/bits/std.cc"),
        "`std` resolves to libstdc++'s own interface unit"
    );

    let found = session
        .index()
        .definitions("std::vector", Path::new("/p/std_demo.cpp"));
    assert!(
        matches!(found, Known::Yes(_)),
        "so a name the module exports is in the index for the importer: {found:?}"
    );
}

/// **`export namespace math { … }` exports the namespace's own name, and its concepts.**
///
/// The export region is stored **per declaration shape**, and `exported_at` is answered from the shapes containing
/// an offset. A namespace and a concept declare no specifiers and own no declarator, so neither used to be a shape at
/// all — and a declaration that is not a shape has no exported flag to read:
///
/// ```text
/// export namespace math {
///     template <typename T> concept Number = …;
///     int add(int, int);            ← exported, because a declarator is a shape
/// }
/// ```
///
/// Measured on a real C++23 module project: `add`, `Vec2` and `divide` were `exported: true` while `math` and
/// `Number` were `false`. The consequence is the one a reader sees as "the module is not in my completion": an
/// importing file only receives **exported** facts from a module unit, so `math` was in the index and invisible
/// there, and `math::add` could not be typed without it.
#[test]
fn an_exported_namespace_and_its_concept_are_exported_facts() {
    use cpp_code_analysis::file::coordinates::FileOffset;
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let unit = "export module math;\n\
                export namespace math {\n\
                template <typename T> concept Number = true;\n\
                int add(int lhs, int rhs);\n\
                }\n";
    let caller = "import math;\nint value = mat;\n";
    let files = MemoryFiles::new()
        .with_file("src/math.cppm", unit)
        .with_file("src/main.cpp", caller);
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session =
        Session::with_config(".", providers, WatchFilter::new("."), CompilerConfig::new());
    session.add_project_files([
        std::path::PathBuf::from("src/math.cppm"),
        std::path::PathBuf::from("src/main.cpp"),
    ]);
    session.index_everything();

    let summary = session
        .index()
        .summary(Path::new("src/math.cppm"))
        .expect("the unit is indexed");
    let exported = |name: &str| {
        summary
            .declarations
            .iter()
            .find(|fact| fact.name == name)
            .map(|fact| fact.exported)
    };
    assert_eq!(exported("math"), Some(true), "the namespace's own name");
    assert_eq!(exported("Number"), Some(true), "and a concept inside it");
    assert_eq!(
        exported("add"),
        Some(true),
        "the function, which always was"
    );

    // **And the consequence the reader sees**: the name is offered in the importing file.
    let view = session
        .view_of_the_rendering_now("src/main.cpp")
        .expect("the caller is held");
    let cursor = caller.find("mat").expect("the fixture writes it") + "mat".len();
    let offered = session.completions(&view, FileOffset::new(cursor));
    let labels: Vec<&str> = offered
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert!(
        labels.contains(&"math"),
        "`math` is a name an importer can write: {labels:?}"
    );
}

/// **A module beside the file that imports it** — the ordinary project layout, and the one the request path missed.
///
/// The two tests above put the interface unit in `lib/modules/`, which is where a *standard* module lives and which
/// the search finds through an include path's sibling `modules/` directory. A project's own modules are beside the
/// file that imports them — `src/main.cpp` says `import math;`, `src/math.cppm` declares it — and that path is found
/// by joining the name onto **the importing file's directory**.
///
/// `Session::module_interface_units_of` passed the importing **file**, so every candidate was
/// `src/main.cpp/math.cppm`: no filesystem has that path, the resolution answered "no file declares `math`", and
/// `read_the_modules_a_file_imports` reported **0** while `imports_a_module_that_is_not_read` stayed true for ever —
/// which made every request in a module file take the session's write lock to discover that there was nothing to
/// read. The fixture has no include paths at all, which is what makes it the one that catches this: with an include
/// path present the sibling `modules/` directory is searched too and the broken first entry is never the one that
/// answers.
#[test]
fn a_module_beside_the_importing_file_is_read_in() {
    use cpp_code_analysis::{DiskFiles, Known, OpenDocuments, Session, SessionFiles, WatchFilter};

    let files = MemoryFiles::new()
        .with_file(
            "src/math.cppm",
            "export module math;\nexport int add(int lhs, int rhs);\n",
        )
        .with_file(
            "src/impl.cpp",
            "module math;\nint add(int lhs, int rhs) { return lhs + rhs; }\n",
        )
        .with_file("src/main.cpp", "import math;\nint x = add(1, 2);\n");

    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session =
        Session::with_config(".", providers, WatchFilter::new("."), CompilerConfig::new());
    session.add_project_files([std::path::PathBuf::from("src/main.cpp")]);
    session.index_everything();

    assert!(
        session.imports_a_module_that_is_not_read(Path::new("src/main.cpp")),
        "the module is not in the index yet — the state a request finds when it arrives first"
    );
    assert_eq!(
        session.read_the_modules_a_file_imports(Path::new("src/main.cpp")),
        1,
        "the interface unit beside the importing file is read in"
    );
    assert_eq!(
        session.index().interface_unit_of("math").as_deref(),
        Some("src/math.cppm"),
        "and the index now knows where `import math;` goes"
    );
    assert!(
        !session.imports_a_module_that_is_not_read(Path::new("src/main.cpp")),
        "so the next request does not take the write lock to ask again"
    );
    let found = session
        .index()
        .definitions("add", Path::new("src/main.cpp"));
    assert!(
        matches!(found, Known::Yes(_)),
        "and the name the module exports is now in the index: {found:?}"
    );

    let _ = (DiskFiles, OpenDocuments::new());
}

/// The test above stops at the query layer, where a name is a name. This one is the thing a user sees: a cursor after
/// `std::` in a file whose only import is the standard module, and the list that comes back. Both halves have to be
/// right and they are different halves — the module read is what puts the standard library's headers in the index,
/// and the qualified-name query is what walks them.
///
/// The layout is the machine's again (`lib/include` is an include path, `lib/modules/std.ixx` is its sibling), and
/// the module is a *sketch* of MSVC's: `export module std;` followed by the headers that hold the names. That is not
/// a simplification for the test's sake — MSVC's `std.ixx` is 3 194 bytes and every one of them is a declaration of
/// the module and an `#include` line, with no declarations of its own.
#[test]
fn a_names_imported_from_the_standard_module_are_offered_after_the_scope() {
    use cpp_code_analysis::{DiskFiles, OpenDocuments, Session, SessionFiles, WatchFilter};

    let main = "import std;\n\nstd::string greeting{\"hi\"};\n";
    let files = MemoryFiles::new()
        .with_file(
            "lib/modules/std.ixx",
            "export module std;\n#include <string>\n#include <vector>\n\
             export namespace std { using std::string; using std::vector; }\n",
        )
        .with_file("lib/include/string", "namespace std { class string {}; }\n")
        .with_file(
            "lib/include/vector",
            "namespace std { template <class T> class vector {}; }\n",
        )
        .with_file("src/main.cpp", main);

    let config = CompilerConfig::new().with_include_path("lib/include");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(".", providers, WatchFilter::new("."), config);
    session.add_project_files([std::path::PathBuf::from("src/main.cpp")]);
    session.want_cooked_reading(Path::new("src/main.cpp"));
    session.index_everything();

    // The read is the step under test, so it is asked for by name rather than left to a handler.
    assert_eq!(
        session.read_the_modules_a_file_imports(Path::new("src/main.cpp")),
        1,
        "the standard module's interface unit is read in"
    );

    let view = session.view("src/main.cpp").expect("the file is held");
    // The cursor the completion is asked about: **after `std::` and before the name**, which is where a reader is
    // when the popup appears. The offset is found from the text rather than written as a number, because a fixture
    // edited above must not silently move the question.
    let after_the_scope = main.find("std::").expect("the fixture writes `std::`") + "std::".len();
    let found = session.completions(&view, file::coordinates::FileOffset::new(after_the_scope));

    let labels: Vec<&str> = found.items.iter().map(|item| item.label.as_str()).collect();

    assert_eq!(
        found.scope, "std",
        "the answer is the names of that scope, and saying which scope it listed is part of the answer"
    );
    assert!(
        labels.contains(&"string") && labels.contains(&"vector"),
        "both exported using-declarations contribute their names: {labels:?}"
    );

    let _ = DiskFiles;
}

/// **What a reader is told when an import names a module nothing in the project declares** — the note, on the line
/// that wrote it.
///
/// This is the other half of the pair that makes `import std;` honest. Reading the standard module in is what makes
/// its names answerable (the tests above); this is what happens when it *cannot* be read — a module the compiler
/// keeps outside the project and nobody has built — where the failure mode this project keeps having to remove is
/// silence. The note is not an error and not a warning: nothing is wrong with the file.
///
/// The range is asserted, not just the text: a note about an import is worth nothing if it is not on the line the
/// import is on, and that is the half that needs the file's tree rather than its summary.
#[test]
fn an_import_nothing_declares_gets_a_note_on_the_line_that_wrote_it() {
    use cpp_code_analysis::{DiskFiles, OpenDocuments, Session, SessionFiles, WatchFilter};

    let source = "// a file whose module is not in this project\nimport mylib;\n\nint main() { return 0; }\n";
    let files = MemoryFiles::new().with_file("src/main.cpp", source);

    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session =
        Session::with_config(".", providers, WatchFilter::new("."), CompilerConfig::new());
    session.add_project_files([std::path::PathBuf::from("src/main.cpp")]);
    // **The ask, and then the pump**: `Session::view` is a request for the cooked reading and answers `None` until
    // something has asked for it — the pair every other fixture in this workspace uses.
    session.want_cooked_reading(Path::new("src/main.cpp"));
    session.index_everything();

    let view = session.view("src/main.cpp").expect("the file is held");
    let notes = session.notes_about_the_modules(&view);

    assert_eq!(notes.len(), 1, "one import, one note: {notes:?}");

    let note = &notes[0];
    assert!(
        note.message.contains("mylib"),
        "the note names the module: {}",
        note.message
    );
    assert!(
        note.message.contains("unknown rather than absent"),
        "and never claims its names do not exist: {}",
        note.message
    );

    // The range covers the `import mylib;` declaration: it starts at the keyword (the note is *about* that line) and
    // it does not run past the declaration — the node's range carries the blank line after it, which is the parser's
    // statement about trivia rather than a second declaration, so the assertion is on where it *starts* and on what
    // it contains.
    let line = "import mylib;";
    let start = source.find(line).expect("the fixture writes it");
    assert_eq!(note.start, start, "the note starts at the `import`");
    assert!(
        source[note.start..note.end].starts_with(line),
        "and the range covers the declaration: {:?}",
        &source[note.start..note.end]
    );
    assert!(
        !source[note.start..note.end].contains("int main"),
        "and stops before the next declaration: {:?}",
        &source[note.start..note.end]
    );

    // A module the project **does** declare gets no note: the reader can go to it, and telling them where their
    // compiler keeps modules would answer a question they did not ask.
    let files = MemoryFiles::new()
        .with_file("src/main.cpp", "import mylib;\n")
        .with_file("src/mylib.ixx", "export module mylib;\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session =
        Session::with_config(".", providers, WatchFilter::new("."), CompilerConfig::new());
    session.add_project_files([
        std::path::PathBuf::from("src/main.cpp"),
        std::path::PathBuf::from("src/mylib.ixx"),
    ]);
    // **The ask, and then the pump** — see the note on the fixture above.
    session.want_cooked_reading(Path::new("src/main.cpp"));
    session.index_everything();

    let view = session.view("src/main.cpp").expect("the file is held");
    assert!(
        session.notes_about_the_modules(&view).is_empty(),
        "a module this project declares is not a note"
    );

    let _ = DiskFiles;
}

/// **A module written in partitions** — the shape `tests/fixtures/modules/partitions.cpp` is built from, by the real
/// compiler (`target/build_partitions.bat`, which prints `14 12 16`).
///
/// A partition is not a module: `export import :area;` is only legal inside `shapes`, and nothing outside may name
/// it. What it *is* is part of the module's interface — an `export import` re-exports what the partition exports —
/// so a reader of a file that says `import shapes;` must see the partition's names. Measured on the fixture before
/// this was wired: `definition("perimeter")` resolved (declared in the interface unit itself) while `rectangle` and
/// `square`, declared in the partition and re-exported, answered `NotDeclaredHere`.
///
/// The file names are the convention MSVC uses for the same fixture (`shapes-area.cppm` for `shapes:area`), so the
/// naming resolution is exercised as well as the graph.
#[test]
fn a_partitions_names_reach_a_file_that_imports_the_module() {
    use cpp_code_analysis::{DiskFiles, Known, OpenDocuments, Session, SessionFiles, WatchFilter};

    let files = MemoryFiles::new()
        .with_file(
            "shapes.cppm",
            "export module shapes;\n\
             export import :area;\n\
             export int perimeter(int, int);\n",
        )
        .with_file(
            "shapes-area.cppm",
            "export module shapes:area;\n\
             export int rectangle(int, int);\n\
             export int square(int);\n",
        )
        .with_file(
            "partitions.cpp",
            "import shapes;\nint area = rectangle(3, 4);\n",
        );

    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session =
        Session::with_config(".", providers, WatchFilter::new("."), CompilerConfig::new());
    session.add_project_files([
        std::path::PathBuf::from("shapes.cppm"),
        std::path::PathBuf::from("shapes-area.cppm"),
        std::path::PathBuf::from("partitions.cpp"),
    ]);
    session.index_everything();

    // The file that says `import shapes;` sees the interface unit's own name…
    let perimeter = session
        .index()
        .definition("perimeter", Path::new("partitions.cpp"));
    assert!(
        matches!(perimeter, Known::Yes(_)),
        "`perimeter` is declared in the interface unit itself: {perimeter:?}"
    );

    // …and the partition's names, which are in another file that only the module's re-export reaches.
    for name in ["rectangle", "square"] {
        let found = session
            .index()
            .definition(name, Path::new("partitions.cpp"));

        assert!(
            matches!(found, Known::Yes(_)),
            "`{name}` is declared in `shapes:area`, which `shapes.cppm` re-exports: {found:?}"
        );
    }

    let _ = DiskFiles;
}

/// **The reader is told about a partition the project does not have** — and told the right thing.
///
/// The failure this covers is the one a partition import looks like from the analysis's side: `import :area;` asks
/// for a *module* named `area` by every reading that treats a partition as a module, nothing declares one, and the
/// note that followed said "no file declares module `area`" — a sentence about a module that does not exist in the
/// language. Measured on the partition fixture with the partition's file removed: the note has to name the module
/// the partition belongs to and the switch MSVC actually wants (`/reference shapes:area=…`, C7621 without it).
///
/// Both directions in one test, because a note that is always emitted is as wrong as one that never is: the same
/// fixture **with** the partition file present must produce no note at all.
#[test]
fn a_partition_the_project_does_not_have_gets_a_note_about_its_module() {
    use cpp_code_analysis::{DiskFiles, OpenDocuments, Session, SessionFiles, WatchFilter};

    let interface = "export module shapes;\nexport import :area;\n";

    // The partition's file is missing: the analysis knows the module `shapes` — and nothing declares `:area`.
    let files = MemoryFiles::new().with_file("src/shapes.cppm", interface);
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session =
        Session::with_config(".", providers, WatchFilter::new("."), CompilerConfig::new());
    session.add_project_files([std::path::PathBuf::from("src/shapes.cppm")]);
    // **The ask, and then the pump** — see the note on the fixture above.
    session.want_cooked_reading(Path::new("src/shapes.cppm"));
    session.index_everything();

    let view = session.view("src/shapes.cppm").expect("the file is held");
    let notes = session.notes_about_the_modules(&view);

    assert_eq!(notes.len(), 1, "one partition import, one note: {notes:?}");
    assert!(
        notes[0].message.contains(":area") && notes[0].message.contains("`shapes`"),
        "the note names the partition and the module it belongs to: {}",
        notes[0].message
    );
    assert!(
        !notes[0].message.contains("declares module `area`"),
        "and never reads a partition as a module: {}",
        notes[0].message
    );

    // The same file with the partition present: nothing to say.
    let files = MemoryFiles::new()
        .with_file("src/shapes.cppm", interface)
        .with_file(
            "src/shapes-area.cppm",
            "export module shapes:area;\nexport int rectangle(int, int);\n",
        );
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session =
        Session::with_config(".", providers, WatchFilter::new("."), CompilerConfig::new());
    session.add_project_files([
        std::path::PathBuf::from("src/shapes.cppm"),
        std::path::PathBuf::from("src/shapes-area.cppm"),
    ]);
    session.want_cooked_reading(Path::new("src/shapes.cppm"));
    session.index_everything();

    let view = session.view("src/shapes.cppm").expect("the file is held");
    assert!(
        session.notes_about_the_modules(&view).is_empty(),
        "the partition's file is in the project, so there is nothing to be told"
    );

    let _ = DiskFiles;
}

#[test]
fn an_import_makes_the_modules_names_visible() {
    use cpp_code_analysis::{DiskFiles, Known, OpenDocuments, Session, SessionFiles, WatchFilter};

    let mut memory = MemoryFiles::new()
        .with_file(
            "mathlib.ixx",
            "export module mathlib;\nexport namespace mathlib { int add(int, int); }\n",
        )
        .with_file(
            "main.cpp",
            "import mathlib;\nint f() { return mathlib::add(1, 2); }\n",
        );

    memory = memory.with_file("unrelated.h", "int elsewhere;\n");

    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("mathlib.ixx"),
        std::path::PathBuf::from("main.cpp"),
    ]);
    session.index_everything();

    let found = session
        .index()
        .definition("mathlib::add", Path::new("main.cpp"));

    assert!(
        matches!(found, Known::Yes(_)),
        "`main.cpp` says `import mathlib;`, so what the module exports is in view: {found:?}"
    );

    let _ = DiskFiles;
}

/// **A plain import belongs to the unit that writes it.** `a_plain` imports `b`; `b` imports and re-exports `c`.
/// A reader of `a_plain` may see `a_plain`'s own export, and `a_plain` itself may see `b`, but neither `b` nor `c`
/// is part of `a_plain`'s interface. `a_reexport` uses `export import b;`, so its reader sees the same chain.
#[test]
fn a_plain_import_does_not_reach_another_modules_importer() {
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let files = MemoryFiles::new()
        .with_file("c.cppm", "export module c;\nexport int from_c();\n")
        .with_file(
            "b.cppm",
            "export module b;\nexport import c;\nexport int from_b();\n",
        )
        .with_file(
            "a_plain.cppm",
            "export module a_plain;\nimport b;\nexport int from_a_plain();\n",
        )
        .with_file(
            "a_reexport.cppm",
            "export module a_reexport;\nexport import b;\nexport int from_a_reexport();\n",
        )
        .with_file("main_plain.cpp", "import a_plain;\nint x = from_c();\n")
        .with_file(
            "main_reexport.cpp",
            "import a_reexport;\nint x = from_c();\n",
        );

    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("c.cppm"),
        std::path::PathBuf::from("b.cppm"),
        std::path::PathBuf::from("a_plain.cppm"),
        std::path::PathBuf::from("a_reexport.cppm"),
        std::path::PathBuf::from("main_plain.cpp"),
        std::path::PathBuf::from("main_reexport.cpp"),
    ]);
    session.index_everything();

    assert!(
        matches!(
            session
                .index()
                .definition("from_b", Path::new("a_plain.cppm")),
            Known::Yes(_)
        ),
        "the unit that writes `import b;` sees b's exported name"
    );
    for name in ["from_b", "from_c"] {
        assert!(
            !matches!(
                session
                    .index()
                    .definition(name, Path::new("main_plain.cpp")),
                Known::Yes(_)
            ),
            "`main_plain` imports a_plain, but a_plain's plain import does not re-export `{name}`"
        );
    }
    for name in ["from_b", "from_c"] {
        assert!(
            matches!(
                session
                    .index()
                    .definition(name, Path::new("main_reexport.cpp")),
                Known::Yes(_)
            ),
            "a_reexport re-exports b, whose own `export import c;` goes with it: `{name}`"
        );
    }
    assert!(
        matches!(
            session
                .index()
                .definition("from_a_plain", Path::new("main_plain.cpp")),
            Known::Yes(_)
        ),
        "a_plain's own export is still visible"
    );

    // **The program read keeps the rule.** `a_plain` is read as a whole unit, and its plain import of b is still
    // not part of what a_plain's importer may write.
    session.did_open("main_plain.cpp", "import a_plain;\nint x = from_c();\n");
    assert!(
        session.queue_the_modules_the_open_files_import() > 0,
        "the open file queues a_plain for its program read"
    );
    session
        .read_a_looked_at_unit()
        .expect("a_plain is read as a program");
    for name in ["from_b", "from_c"] {
        assert!(
            !matches!(
                session
                    .index()
                    .definition(name, Path::new("main_plain.cpp")),
                Known::Yes(_)
            ),
            "the module's program read does not turn its plain import into a re-export: `{name}`"
        );
    }
}

/// **A header-unit import is an import too.** A header unit exports what the header declares, but only an
/// `export import` of that header unit makes its declarations part of the module's own interface.
#[test]
fn a_plain_header_unit_import_does_not_reach_another_modules_importer() {
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let files = MemoryFiles::new()
        .with_file("h.h", "int from_header();\n")
        .with_file(
            "hp.cppm",
            "export module hp;\nimport \"h.h\";\nexport int from_hp();\n",
        )
        .with_file(
            "hr.cppm",
            "export module hr;\nexport import \"h.h\";\nexport int from_hr();\n",
        )
        .with_file("main_hp.cpp", "import hp;\nint x = from_header();\n")
        .with_file("main_hr.cpp", "import hr;\nint x = from_header();\n");

    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("h.h"),
        std::path::PathBuf::from("hp.cppm"),
        std::path::PathBuf::from("hr.cppm"),
        std::path::PathBuf::from("main_hp.cpp"),
        std::path::PathBuf::from("main_hr.cpp"),
    ]);
    session.index_everything();

    assert!(
        !matches!(
            session
                .index()
                .definition("from_header", Path::new("main_hp.cpp")),
            Known::Yes(_)
        ),
        "hp imports the header unit plainly, so its importer does not see what the header declares"
    );
    assert!(
        matches!(
            session
                .index()
                .definition("from_header", Path::new("main_hr.cpp")),
            Known::Yes(_)
        ),
        "hr re-exports the header unit, so its importer sees the header's declaration"
    );

    session.did_open("main_hp.cpp", "import hp;\nint x = from_header();\n");
    assert!(
        session.queue_the_modules_the_open_files_import() > 0,
        "the open file queues hp for its program read"
    );
    session
        .read_a_looked_at_unit()
        .expect("hp is read as a program");
    assert!(
        !matches!(
            session
                .index()
                .definition("from_header", Path::new("main_hp.cpp")),
            Known::Yes(_)
        ),
        "hp's program read does not turn its plain header-unit import into a re-export"
    );
}

/// **A partition is not a module, and a plain partition import does not re-export it.** `export import :part;`
/// is the form that makes a partition's names part of the module's interface.
#[test]
fn a_plain_partition_import_does_not_reach_another_modules_importer() {
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let files = MemoryFiles::new()
        .with_file(
            "pp.cppm",
            "export module pp;\nimport :part;\nexport int from_pp();\n",
        )
        .with_file(
            "pp-part.cppm",
            "export module pp:part;\nexport int plain_partition_name();\n",
        )
        .with_file(
            "pr.cppm",
            "export module pr;\nexport import :part;\nexport int from_pr();\n",
        )
        .with_file(
            "pr-part.cppm",
            "export module pr:part;\nexport int reexported_partition_name();\n",
        )
        .with_file(
            "main_pp.cpp",
            "import pp;\nint x = plain_partition_name();\n",
        )
        .with_file(
            "main_pr.cpp",
            "import pr;\nint x = reexported_partition_name();\n",
        );

    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("pp.cppm"),
        std::path::PathBuf::from("pp-part.cppm"),
        std::path::PathBuf::from("pr.cppm"),
        std::path::PathBuf::from("pr-part.cppm"),
        std::path::PathBuf::from("main_pp.cpp"),
        std::path::PathBuf::from("main_pr.cpp"),
    ]);
    session.index_everything();

    assert!(
        !matches!(
            session
                .index()
                .definition("plain_partition_name", Path::new("main_pp.cpp")),
            Known::Yes(_)
        ),
        "pp imports :part plainly, so pp's importer does not see the partition's export"
    );
    assert!(
        matches!(
            session
                .index()
                .definition("reexported_partition_name", Path::new("main_pr.cpp")),
            Known::Yes(_)
        ),
        "pr re-exports :part, so pr's importer sees the partition's export"
    );

    session.did_open(
        "main_pp.cpp",
        "import pp;\nint x = plain_partition_name();\n",
    );
    assert!(
        session.queue_the_modules_the_open_files_import() > 0,
        "the open file queues pp for its program read"
    );
    session
        .read_a_looked_at_unit()
        .expect("pp is read as a program");
    assert!(
        !matches!(
            session
                .index()
                .definition("plain_partition_name", Path::new("main_pp.cpp")),
            Known::Yes(_)
        ),
        "pp's program read does not turn its plain partition import into a re-export"
    );
}

/// **Only a primary implementation unit gets the implicit interface import.**
///
/// [module.unit]/8: a module-declaration with neither `export` nor a module-partition implicitly imports the
/// primary interface. A partition implementation unit (`module m:part;`) has a module-partition, so it does not
/// implicitly import either the primary interface or its partition interface; it has to write `import :part;`.
#[test]
fn only_a_primary_implementation_unit_gets_an_implicit_import() {
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let files = MemoryFiles::new()
        .with_file(
            "m.cppm",
            "export module m;\nexport int from_primary();\n",
        )
        .with_file(
            "m-part.cppm",
            "export module m:part;\nexport int from_part();\n",
        )
        .with_file(
            "m-impl.cpp",
            "module m;\nint use_primary = from_primary();\n",
        )
        .with_file(
            "m-part-impl.cpp",
            "module m:part;\nint use_without_import = from_part();\nint no_primary_either = from_primary();\n",
        )
        .with_file(
            "m-other.cppm",
            "export module m:other;\nexport int from_other();\n",
        )
        .with_file(
            "m-other-impl.cpp",
            "module m:other;\nimport :other;\nint use_with_import = from_other();\n",
        );

    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("m.cppm"),
        std::path::PathBuf::from("m-part.cppm"),
        std::path::PathBuf::from("m-impl.cpp"),
        std::path::PathBuf::from("m-part-impl.cpp"),
        std::path::PathBuf::from("m-other.cppm"),
        std::path::PathBuf::from("m-other-impl.cpp"),
    ]);
    session.index_everything();

    assert!(
        matches!(
            session
                .index()
                .definition("from_primary", Path::new("m-impl.cpp")),
            Known::Yes(_)
        ),
        "a primary implementation unit implicitly sees the primary interface"
    );
    for name in ["from_part", "from_primary"] {
        assert!(
            !matches!(
                session
                    .index()
                    .definition(name, Path::new("m-part-impl.cpp")),
                Known::Yes(_)
            ),
            "a partition implementation unit has no implicit import of `{name}`"
        );
    }
    assert!(
        matches!(
            session
                .index()
                .definition("from_other", Path::new("m-other-impl.cpp")),
            Known::Yes(_)
        ),
        "an explicit `import :other;` supplies the partition interface's name"
    );
}

/// **A private module fragment is not part of the interface.** An importer cannot name what is declared after
/// `module : private;`, whether it was written plainly, with an `export` token (ill-formed while editing), or
/// brought in by an include or import written in the fragment.
#[test]
fn a_private_module_fragment_is_not_visible_to_importers() {
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let files = MemoryFiles::new()
        .with_file(
            "m.cppm",
            "export module m;\nexport int shown();\nmodule : private;\nint hidden();\nexport int wrongly_exported();\n",
        )
        .with_file(
            "main_m.cpp",
            "import m;\nint a = shown();\nint b = hidden();\nint c = wrongly_exported();\n",
        )
        .with_file(
            "b.cppm",
            "export module b;\nexport int from_b();\n",
        )
        .with_file(
            "mp.cppm",
            "export module mp;\nmodule : private;\nimport b;\n#include \"private.h\"\n",
        )
        .with_file("private.h", "int hidden_header();\n")
        .with_file("main_mp.cpp", "import mp;\nint y = hidden_header();\n");

    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("m.cppm"),
        std::path::PathBuf::from("main_m.cpp"),
        std::path::PathBuf::from("b.cppm"),
        std::path::PathBuf::from("mp.cppm"),
        std::path::PathBuf::from("private.h"),
        std::path::PathBuf::from("main_mp.cpp"),
    ]);
    session.index_everything();

    assert!(
        matches!(
            session.index().definition("shown", Path::new("main_m.cpp")),
            Known::Yes(_)
        ),
        "the declaration before the fragment remains exported"
    );
    for name in ["hidden", "wrongly_exported", "hidden_header", "from_b"] {
        let importer = if name == "hidden" || name == "wrongly_exported" {
            "main_m.cpp"
        } else {
            "main_mp.cpp"
        };
        assert!(
            !matches!(
                session.index().definition(name, Path::new(importer)),
                Known::Yes(_)
            ),
            "a private module fragment does not export `{name}`"
        );
    }

    // The module's program read must not put the fragment's header into the importer's view through its closure.
    session.did_open("main_mp.cpp", "import mp;\nint y = hidden_header();\n");
    assert!(
        session.queue_the_modules_the_open_files_import() > 0,
        "the open file queues mp for its program read"
    );
    session
        .read_a_looked_at_unit()
        .expect("mp is read as a program");
    for name in ["hidden_header", "from_b"] {
        assert!(
            !matches!(
                session.index().definition(name, Path::new("main_mp.cpp")),
                Known::Yes(_)
            ),
            "mp's program read does not expose its private fragment's `{name}`"
        );
    }
}

/// **An import inside a condition follows the condition in force at its own offset.** A dead branch does not import
/// the module, a live branch does, and a macro defined earlier in the same file decides which is which — both for
/// the file's own imports and for an `export import` behind a module.
#[test]
fn conditional_imports_are_selected_by_the_condition_in_force() {
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let files = MemoryFiles::new()
        .with_file(
            "hidden.cppm",
            "export module hidden;\nexport int from_hidden();\n",
        )
        .with_file(
            "bridge_off.cppm",
            "export module bridge_off;\n#if 0\nexport import hidden;\n#endif\n",
        )
        .with_file(
            "bridge_on.cppm",
            "export module bridge_on;\n#if 1\nexport import hidden;\n#endif\n",
        )
        .with_file("root_off.cpp", "#if 0\nimport hidden;\n#endif\n")
        .with_file("root_on.cpp", "#if 1\nimport hidden;\n#endif\n")
        .with_file(
            "local_off.cpp",
            "#define USE_HIDDEN 0\n#if USE_HIDDEN\nimport hidden;\n#endif\n",
        )
        .with_file(
            "local_on.cpp",
            "#define USE_HIDDEN 1\n#if USE_HIDDEN\nimport hidden;\n#endif\n",
        )
        .with_file("main_bridge_off.cpp", "import bridge_off;\n")
        .with_file("main_bridge_on.cpp", "import bridge_on;\n");

    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files(
        [
            "hidden.cppm",
            "bridge_off.cppm",
            "bridge_on.cppm",
            "root_off.cpp",
            "root_on.cpp",
            "local_off.cpp",
            "local_on.cpp",
            "main_bridge_off.cpp",
            "main_bridge_on.cpp",
        ]
        .into_iter()
        .map(std::path::PathBuf::from),
    );
    session.index_everything();

    for (importer, visible) in [
        ("root_off.cpp", false),
        ("root_on.cpp", true),
        ("local_off.cpp", false),
        ("local_on.cpp", true),
        ("main_bridge_off.cpp", false),
        ("main_bridge_on.cpp", true),
    ] {
        let found = session
            .index()
            .definition("from_hidden", Path::new(importer));
        assert_eq!(
            matches!(found, Known::Yes(_)),
            visible,
            "`from_hidden` from {importer}: {found:?}"
        );
    }
}

/// **The module rules are diagnostics, not notes.** Each shape here is a module mistake the language rejects —
/// duplicate interface units, an import cycle, a unit that can only be imported through an implementation,
/// mismatched module or partition names, a misplaced `export`, and a header unit that names no header.
#[test]
fn module_mistakes_are_reported_with_their_own_codes() {
    use cpp_code_analysis::sema::check::diagnostic_code::DiagnosticCode;
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    fn codes<F: FileProvider + Clone>(session: &Session<F>, path: &str) -> Vec<DiagnosticCode> {
        session
            .diagnostics(Path::new(path))
            .expect("a cooked reading")
            .checks
            .into_iter()
            .map(|finding| finding.code)
            .collect()
    }

    // Two primary interface units for one module.
    let files = MemoryFiles::new()
        .with_file("a.cppm", "export module duplicate;\n")
        .with_file("b.cppm", "export module duplicate;\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("a.cppm"),
        std::path::PathBuf::from("b.cppm"),
    ]);
    session.want_cooked_reading(Path::new("a.cppm"));
    session.index_everything();
    let found = codes(&session, "a.cppm");
    assert!(
        found.contains(&DiagnosticCode::ModuleInterfaceDuplicate),
        "{found:?}"
    );

    // A module interface importing another in a cycle.
    let files = MemoryFiles::new()
        .with_file("cycle_a.cppm", "export module cycle_a;\nimport cycle_b;\n")
        .with_file("cycle_b.cppm", "export module cycle_b;\nimport cycle_a;\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("cycle_a.cppm"),
        std::path::PathBuf::from("cycle_b.cppm"),
    ]);
    session.want_cooked_reading(Path::new("cycle_a.cppm"));
    session.index_everything();
    let found = codes(&session, "cycle_a.cppm");
    assert!(
        found.contains(&DiagnosticCode::ModuleImportCycle),
        "{found:?}"
    );

    // An import that can only find an implementation unit.
    let files = MemoryFiles::new()
        .with_file("hidden.cppm", "module hidden;\nint value;\n")
        .with_file("main.cpp", "import hidden;\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("hidden.cppm"),
        std::path::PathBuf::from("main.cpp"),
    ]);
    session.want_cooked_reading(Path::new("main.cpp"));
    session.index_everything();
    let found = codes(&session, "main.cpp");
    assert!(
        found.contains(&DiagnosticCode::ModuleImportImplementation),
        "{found:?}"
    );

    // The same for a partition implementation unit.
    let files = MemoryFiles::new()
        .with_file("mp.cppm", "export module mp;\nimport :part;\n")
        .with_file("mp-part.cppm", "module mp:part;\nint value;\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("mp.cppm"),
        std::path::PathBuf::from("mp-part.cppm"),
    ]);
    session.want_cooked_reading(Path::new("mp.cppm"));
    session.index_everything();
    let found = codes(&session, "mp.cppm");
    assert!(
        found.contains(&DiagnosticCode::ModuleImportImplementation),
        "{found:?}"
    );

    // An implementation unit the naming convention does not propose still exists in the project.
    let files = MemoryFiles::new()
        .with_file("located_impl.cppm", "module located;\nint value;\n")
        .with_file("main.cpp", "import located;\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("located_impl.cppm"),
        std::path::PathBuf::from("main.cpp"),
    ]);
    session.want_cooked_reading(Path::new("main.cpp"));
    session.index_everything();
    let found = codes(&session, "main.cpp");
    assert!(
        found.contains(&DiagnosticCode::ModuleImportImplementation),
        "{found:?}"
    );

    // A conventional module file that declares a different module.
    let files = MemoryFiles::new()
        .with_file("wrong.cppm", "export module other;\n")
        .with_file("main.cpp", "import wrong;\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("wrong.cppm"),
        std::path::PathBuf::from("main.cpp"),
    ]);
    session.want_cooked_reading(Path::new("main.cpp"));
    session.index_everything();
    let found = codes(&session, "main.cpp");
    assert!(
        found.contains(&DiagnosticCode::ModuleNameMismatch),
        "{found:?}"
    );

    // A partition file that declares a different partition.
    let files = MemoryFiles::new()
        .with_file("m.cppm", "export module m;\nimport :part;\n")
        .with_file("m-part.cppm", "export module m:other;\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("m.cppm"),
        std::path::PathBuf::from("m-part.cppm"),
    ]);
    session.want_cooked_reading(Path::new("m.cppm"));
    session.index_everything();
    let found = codes(&session, "m.cppm");
    assert!(
        found.contains(&DiagnosticCode::ModulePartitionMismatch),
        "{found:?}"
    );

    // `export` after the private module fragment, and in an implementation unit.
    let files = MemoryFiles::new()
        .with_file(
            "private_export.cppm",
            "export module private_export;\nexport int shown();\nmodule : private;\nexport int hidden();\n",
        )
        .with_file("impl_export.cppm", "module impl_export;\nexport int value;\n")
        .with_file(
            "global_export.cppm",
            "module;\nexport int early();\nexport module global_export;\n",
        );
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("private_export.cppm"),
        std::path::PathBuf::from("impl_export.cppm"),
        std::path::PathBuf::from("global_export.cppm"),
    ]);
    session.want_cooked_reading(Path::new("private_export.cppm"));
    session.want_cooked_reading(Path::new("impl_export.cppm"));
    session.want_cooked_reading(Path::new("global_export.cppm"));
    session.index_everything();
    for path in [
        "private_export.cppm",
        "impl_export.cppm",
        "global_export.cppm",
    ] {
        let found = codes(&session, path);
        assert!(
            found.contains(&DiagnosticCode::ModuleExportMisplaced),
            "{path}: {found:?}"
        );
    }

    // A header unit whose header no include search finds.
    let files =
        MemoryFiles::new().with_file("main.cpp", "import <definitely_missing_header_unit>;\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([std::path::PathBuf::from("main.cpp")]);
    session.want_cooked_reading(Path::new("main.cpp"));
    session.index_everything();
    let found = codes(&session, "main.cpp");
    assert!(
        found.contains(&DiagnosticCode::ModuleHeaderUnitNotFound),
        "{found:?}"
    );

    // A header unit that does resolve is not reported.
    let files = MemoryFiles::new()
        .with_file("main.cpp", "import \"present.h\";\n")
        .with_file("present.h", "int value;\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("main.cpp"),
        std::path::PathBuf::from("present.h"),
    ]);
    session.want_cooked_reading(Path::new("main.cpp"));
    session.index_everything();
    let found = codes(&session, "main.cpp");
    assert!(
        !found.contains(&DiagnosticCode::ModuleHeaderUnitNotFound),
        "{found:?}"
    );

    // A header-unit import that names a module interface is not importing a header unit at all.
    let files = MemoryFiles::new()
        .with_file("m.cppm", "export module m;\nexport int value();\n")
        .with_file("main.cpp", "import \"m.cppm\";\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("m.cppm"),
        std::path::PathBuf::from("main.cpp"),
    ]);
    session.want_cooked_reading(Path::new("main.cpp"));
    session.index_everything();
    let found = codes(&session, "main.cpp");
    assert!(
        found.contains(&DiagnosticCode::ModuleHeaderUnitIsModule),
        "{found:?}"
    );
}

/// **GCC's standard module is a source file inside the include tree** — `<c++ include>/bits/std.cc`.
///
/// MSVC ships `modules/std.ixx` beside its include directory; libstdc++ ships the module *source* as
/// `bits/std.cc` **inside** it, and nothing in the project includes that file, so without this read `import std;`
/// resolves to nothing and every name it exports is unknown.
///
/// The layout is the machine's (`lib/gcc/x86_64-w64-mingw32/15.1.0/include/c++/bits/std.cc` on this one): the
/// include path is the `c++` root, `bits/` is inside it, and the importing file is in another directory altogether.
/// The file's own shape is the real one — a global module fragment, `export module std;`, then exported names.
#[test]
fn the_gcc_standard_module_is_found_at_bits_std_cc() {
    use cpp_code_analysis::{DiskFiles, Known, OpenDocuments, Session, SessionFiles, WatchFilter};

    let files = MemoryFiles::new()
        .with_file(
            "gcc/include/c++/bits/std.cc",
            "module;\n#define _GLIBCXX_USE_TBB_PAR_BACKEND 0\n\
             export module std;\n\n\
             export namespace std { class string {}; }\n\
             export namespace std::inline literals::inline chrono_literals { int size(); }\n",
        )
        .with_file("src/main.cpp", "import std;\nstd::string greeting;\n");

    let config = CompilerConfig::new().with_include_path("gcc/include/c++");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(".", providers, WatchFilter::new("."), config);
    session.add_project_files([std::path::PathBuf::from("src/main.cpp")]);
    session.index_everything();

    assert!(
        !matches!(
            session
                .index()
                .definition("std::string", Path::new("src/main.cpp")),
            Known::Yes(_)
        ),
        "before the read, nothing has seen `bits/std.cc`"
    );

    assert_eq!(
        session.read_the_modules_a_file_imports(Path::new("src/main.cpp")),
        1,
        "one interface unit: the module source"
    );

    assert_eq!(
        session.index().interface_unit_of("std").as_deref(),
        Some("gcc/include/c++/bits/std.cc"),
        "and the index now knows which file `import std;` reaches"
    );

    assert!(
        matches!(
            session
                .index()
                .definition("std::string", Path::new("src/main.cpp")),
            Known::Yes(_)
        ),
        "`std::string` is declared inside the exported namespace the module source writes"
    );

    assert_eq!(
        session.read_the_modules_a_file_imports(Path::new("src/main.cpp")),
        0,
        "the second ask costs nothing — the property the request-driven design rests on"
    );

    let _ = DiskFiles;
}
/// **The pump's half of the same story**: the interface unit is *queued*, not read, so a long closure is paid for in
/// slices rather than in one write hold.
///
/// [`Session::read_the_modules_a_file_imports`] reads the whole closure before it returns — the right trade for a
/// request that is already waiting on an answer, and the wrong one for the pump (whose write holds are measured in
/// milliseconds) or for a *diagnostic*, which is a read and must not add files to the index at all.
///
/// **The pump's program step is part of the test.** `index_everything` drains the file work, and a module interface
/// unit is not a file anything includes: it is read by the pump's own step ([`Session::read_a_looked_at_unit`], which
/// [`Session::read_a_program_now`] gates behind the idle clock), and that read is what files the exports an importer
/// sees. This test used to assert the names without it and passed only when a previous run had left a cooked record in
/// the shared `.cppls` cache — cold, `std::string` did not resolve while `interface_unit_of("std")` already did.
#[test]
fn the_interface_unit_of_an_imported_module_can_be_queued_instead_of_read() {
    use cpp_code_analysis::{DiskFiles, Known, OpenDocuments, Session, SessionFiles, WatchFilter};

    let files = MemoryFiles::new()
        .with_file(
            "gcc/include/c++/bits/std.cc",
            "module;\nexport module std;\nexport namespace std { class string {}; }\n",
        )
        .with_file("src/main.cpp", "import std;\nstd::string greeting;\n");

    let config = CompilerConfig::new().with_include_path("gcc/include/c++");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(".", providers, WatchFilter::new("."), config);
    session.add_project_files([std::path::PathBuf::from("src/main.cpp")]);
    session.index_everything();

    // The pump's question is about **open** documents — the ones a reader is looking at and whose imports are worth
    // paying for — so nothing is queued until the file is open.
    assert_eq!(
        session.queue_the_modules_the_open_files_import(),
        0,
        "no open document imports anything yet"
    );

    session.did_open(
        Path::new("src/main.cpp"),
        "import std;\nstd::string greeting;\n",
    );
    // The pump asks after a drain, so the file has a summary again by then — an edit drops it, and a summary is what
    // names the modules a file imports.
    session.index_everything();

    assert_eq!(
        session.queue_the_modules_the_open_files_import(),
        1,
        "the open file's `import std;` names one interface unit"
    );
    assert_eq!(
        session.queue_the_modules_the_open_files_import(),
        0,
        "an already-queued unit is not queued again, so the pump can reach its program-read step"
    );
    assert!(
        session.pending_work() > 0,
        "queued rather than read: the unit is work for the pump, not a write hold taken here"
    );
    assert_eq!(
        session.index().interface_unit_of("std").as_deref(),
        None,
        "and the index does not know it yet — that is what the slices are for"
    );

    session.index_everything();

    assert_eq!(
        session.index().interface_unit_of("std").as_deref(),
        Some("gcc/include/c++/bits/std.cc"),
        "after the drain the module is in the index"
    );
    // **The exports come from the *program* read, which the pump takes after its queue drains.** `index_everything`
    // drains the file work; a module unit is not a file anything includes, so it is read by the pump's own loop —
    // `pending_units` is the count of units still wanted and `read_a_program_now` is the slice that takes one.
    assert_eq!(
        session.pending_units(),
        1,
        "the queue asked for the module's unit as a program"
    );
    assert!(
        session.read_a_looked_at_unit().is_some(),
        "the pump reads the unit it was asked for — the clock-free entry point, because a test is the signal \
         that now is the moment"
    );
    assert_eq!(session.pending_units(), 0, "and nothing is left wanted");
    assert!(
        matches!(
            session
                .index()
                .definition("std::string", Path::new("src/main.cpp")),
            Known::Yes(_)
        ),
        "and the names it exports resolve from the importing file"
    );

    assert_eq!(
        session.queue_the_modules_the_open_files_import(),
        0,
        "the second ask finds the module already in the index and queues nothing"
    );

    let _ = DiskFiles;
}

/// **Only the modules an open file imports are queued.** The project-wide fallback that finds an interface whose
/// summary has not been read yet must not run once the importing file has a summary: it queued every `.cppm` in the
/// project for every open file, and opening `json_demo.cpp` in `test_module` started a whole-program read for each
/// of the project's unrelated module interfaces.
#[test]
fn an_unimported_project_module_is_not_queued_for_an_open_file() {
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let files = MemoryFiles::new()
        .with_file("/p/main.cpp", "import a;\nint use() { return 0; }\n")
        .with_file("/p/a.cppm", "export module a;\nexport int a_value();\n")
        .with_file("/p/b.cppm", "export module b;\nexport int b_value();\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::new(),
    );
    session.add_project_files([
        std::path::PathBuf::from("/p/main.cpp"),
        std::path::PathBuf::from("/p/a.cppm"),
        std::path::PathBuf::from("/p/b.cppm"),
    ]);
    session.did_open("/p/main.cpp", "import a;\nint use() { return 0; }\n");
    session.index_everything();

    assert_eq!(
        session.queue_the_modules_the_open_files_import(),
        1,
        "only the imported module is a program the open file needs"
    );
}

/// **An import jump reads the rendering's offsets.** Comments and blank lines before an `import` are removed by
/// the rendering; passing the file's own offset to a query over the rendering tree missed its import range, so
/// Ctrl-click on `import math;` stopped naming `math.cppm`.
#[test]
fn an_import_jump_uses_the_rendering_offset() {
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let source = "// a comment the rendering drops\n\nimport math;\n";
    let files = MemoryFiles::new()
        .with_file("/p/main.cpp", source)
        .with_file("/p/math.cppm", "export module math;\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::new(),
    );
    session.add_project_files([
        std::path::PathBuf::from("/p/main.cpp"),
        std::path::PathBuf::from("/p/math.cppm"),
    ]);
    session.did_open("/p/main.cpp", source);
    session.index_everything();
    let view = session
        .view_of_the_rendering_now(Path::new("/p/main.cpp"))
        .expect("a view");
    let in_the_file = source.find("math").expect("the module name");
    let reading = view
        .reading_offset_of(file::coordinates::FileOffset::new(in_the_file))
        .expect("the import is in the rendering");
    let target = session
        .module_unit_at(&view, reading)
        .expect("the import names its interface unit");
    assert!(target.file.ends_with("math.cppm"), "{target:?}");
    assert_eq!(target.name, "math");
}

/// **A module whose interface the index already names still gets its program read.**
///
/// An external wrapper interface (`export module m; #include <m.hpp>`) can be in the project list — a compile database
/// names it — while every exported declaration lives in the included header. The index knows which file declares the
/// module, so the old queue asked only for modules it could *not* name and never cooked this one; the header kept a raw
/// summary with every macro unexpanded. The interface unit is a program root even when its name is already known.
#[test]
fn a_known_module_interface_is_still_queued_for_its_program() {
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let files = MemoryFiles::new()
        .with_file(
            "/ext/ext.cppm",
            "module;\n#include \"value.h\"\nexport module ext;\n",
        )
        .with_file("/ext/value.h", "export int answer();\n")
        .with_file("/p/main.cpp", "import ext;\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::new(),
    );
    session.add_project_files([
        std::path::PathBuf::from("/p/main.cpp"),
        std::path::PathBuf::from("/ext/ext.cppm"),
    ]);
    session.did_open("/p/main.cpp", "import ext;\n");
    session.index_everything();

    assert_eq!(
        session.index().interface_unit_of("ext").as_deref(),
        Some("/ext/ext.cppm"),
        "the interface is already in the index"
    );
    assert_eq!(
        session.queue_the_modules_the_open_files_import(),
        1,
        "and is still a program root: its included header is where the exports are"
    );
    assert!(
        session.pending_units() > 0,
        "the pump has the program read queued"
    );

    let reading = session
        .read_a_looked_at_unit()
        .expect("the queued interface is read as a program");
    assert!(
        reading.files >= 2,
        "the program read includes the interface's header: {reading:?}"
    );
    assert!(
        session
            .index()
            .cooked_declarations(Path::new("/ext/value.h"))
            .is_some_and(|facts| !facts.is_empty()),
        "and files the header's declarations"
    );
    assert_eq!(
        session.queue_the_modules_the_open_files_import(),
        0,
        "after the program read the same interface is not queued again"
    );
}

/// **The macro environment of a module's header is the unit's, and an `#undef` at the end does not hide a use.**
///
/// This is the mechanism the nlohmann/json fixture exposed: `JSON_TRY` is defined by an included `macro_scope.hpp`
/// and removed by an included `macro_unscope.hpp` at the end of `json.hpp`. The header's last binding for the name is
/// the removal, so a positional lookup that took only the last binding rejected the use and left `JSON_TRY` in the
/// rendering — the parser then recovered by swallowing the class's remaining members.
#[test]
fn a_module_units_header_keeps_a_macro_that_is_undefed_after_the_use() {
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let header = "#define JSON_TRY try\n\
                  struct S {\n\
                      void f() { JSON_TRY { } }\n\
                      void later();\n\
                  };\n\
                  #undef JSON_TRY\n";
    let files = MemoryFiles::new()
        .with_file("/ext/value.h", header)
        .with_file(
            "/ext/ext.cppm",
            "module;\n#include \"value.h\"\nexport module ext;\nexport using ::S;\n",
        )
        .with_file("/p/main.cpp", "import ext;\nS value;\n");
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::new(),
    );
    session.add_project_files([
        std::path::PathBuf::from("/p/main.cpp"),
        std::path::PathBuf::from("/ext/ext.cppm"),
    ]);
    session.index_everything();

    let reading = session
        .read_the_unit(Path::new("/ext/ext.cppm"))
        .expect("the module interface is a program");
    assert_eq!(
        reading.files, 2,
        "the interface and its header: {reading:?}"
    );

    let facts = session
        .index()
        .cooked_declarations(Path::new("/ext/value.h"))
        .expect("the header was read in the unit");
    let later = facts
        .iter()
        .find(|fact| fact.name.as_str() == "later")
        .expect("the member after the macro use");
    assert_eq!(
        later.scope.as_deref(),
        Some("S"),
        "the member after `JSON_TRY` is still in the class, not inside `f`"
    );
}

/// **A module interface unit is read as a translation unit, and its closure's facts come from that reading.**
///
/// `import std;` names a module, not a file, so nothing includes `bits/std.cc`; it arrives through
/// `queue_the_modules_a_file_imports`. It used to be queued for a *per-file* cook, whose renderer treats `#include`
/// as a boundary — so every header in the closure kept its **raw** summary, and a raw summary of a header that writes
/// a class head twice under `#if`/`#else` mis-pairs its braces: measured on libstdc++'s `shared_ptr_base.h`,
/// `__shared_ptr_access` was filed as a nested class of `_Sp_counted_ptr_inplace` and every one of its members became
/// unreachable.
///
/// The compiler's reading is the program read: the closure walked, every file rendered **in this unit's environment**,
/// parsed once, and every file's declarations filed from the rendered text. This pins that the session now does that
/// for a module unit — the unit is a program the pump reads, not only a file it cooks.
#[test]
fn a_module_unit_is_read_as_a_translation_unit() {
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let std_cc = "module;\n#include <bits/thing.h>\nexport module std;\nexport namespace std { }\n";
    let thing = "namespace std {\nstruct Widget {\n    void go();\n};\n}\n";
    let demo = "import std;\nint main() { return 0; }\n";
    let files = MemoryFiles::new()
        .with_file("/inc/bits/std.cc", std_cc)
        .with_file("/inc/bits/thing.h", thing)
        .with_file("/p/std_demo.cpp", demo);
    let mut config = CompilerConfig::new();
    config.include_paths = vec![IncludePath::system("/inc")];
    let mut session = Session::with_config(
        "/p",
        SessionFiles::new(OpenDocuments::new(), files),
        WatchFilter::new("/p"),
        config,
    );
    session.add_project_files([std::path::PathBuf::from("/p/std_demo.cpp")]);
    session.did_open("/p/std_demo.cpp", demo);
    session.index_everything();
    let mut rounds = 0;
    while session.pending() > 0 && rounds < 200 {
        session.advance(16);
        rounds += 1;
    }

    assert_eq!(
        session.read_the_modules_a_file_imports(Path::new("/p/std_demo.cpp")),
        1,
        "the request path finds the interface unit"
    );
    let mut rounds = 0;
    while session.pending() > 0 && rounds < 400 {
        session.advance(16);
        rounds += 1;
    }

    // The importer's own program first (it is an open document), then the interface unit as a program.
    // **The interface unit is read as a program** — and it comes **first**, because a module is a dependency of the
    // files that import it: until `bits/std.cc` has been read as a translation unit, every header in its closure
    // answers from its raw summary. The importer's own program follows.
    let unit = session
        .read_a_looked_at_unit()
        .expect("the interface unit is a program — that is what this test is about");
    assert!(
        unit.files >= 2,
        "a program read of `bits/std.cc` reads its closure, not one file: {unit:?}"
    );
    let _opened = session.read_a_looked_at_unit();
    // **And the importer itself is not read as a program**: its `import std;` is not an `#include`, so a unit read
    // of that file would read it *alone* and replace its rendering with one that has no `std` in it at all.
    let opened = session.read_a_looked_at_unit();
    assert!(
        opened.is_none(),
        "a file that imports a module is served by the module's reading: {opened:?}"
    );
    let header = Path::new("/inc/bits/thing.h");
    let declarations = session
        .index()
        .cooked_declarations(header)
        .expect("the header has a reading from the unit that included it");
    assert!(
        declarations
            .iter()
            .any(|declaration| &*declaration.name == "Widget"),
        "and `Widget` is one of its declarations: {declarations:?}"
    );
    // **And a question asked from the importer is asked of the module's build.** `import std;` is not an `#include`:
    // the importer's own text was never read as a program — a unit read of it is one file with no `std` in it — so the
    // program this file is compiled with is the module's. Answering with it is what makes `std::string`'s lookups use
    // the readings the module was built from, instead of whichever program read a header most recently.
    assert_eq!(
        session
            .index()
            .the_program_that_read(Path::new("/p/std_demo.cpp")),
        session
            .index()
            .the_program_that_read(Path::new("/inc/bits/std.cc")),
        "a file that imports a module is compiled with the module's build"
    );
}

/// **A module's partition is found by the name a project actually writes**, and an importer sees its names.
///
/// `test_module` names its partition files `<module>_<partition>.cppm` — `geometry_shapes.cppm` beside
/// `geometry.cppm` — which the candidate list did not know: it tried `geometry-shapes`, `geometry/shapes` and
/// `geometry.shapes`, so `export import :shapes;` in the primary interface resolved to nothing, and a file that
/// imports the module saw neither `Rect` nor `rect_area`. Measured with `tests/partition_probe.rs` and the real
/// project (`docs/worklog.md`).
///
/// The fixture spells the same shape in memory: a primary interface that re-exports two partitions, and a `.cpp` that
/// imports the module and uses what the partitions export.
#[test]
fn a_partition_named_with_an_underscore_is_found_and_its_names_are_visible() {
    use cpp_code_analysis::{OpenDocuments, Session, SessionFiles, WatchFilter};

    let files = MemoryFiles::new()
        .with_file(
            "src/geometry.cppm",
            "export module geometry;\nexport import :shapes;\nexport import :area;\n",
        )
        .with_file(
            "src/geometry_shapes.cppm",
            "export module geometry:shapes;\nexport struct Rect {\n    double width;\n};\n",
        )
        .with_file(
            "src/geometry_area.cppm",
            "export module geometry:area;\nimport :shapes;\nexport double rect_area(const Rect &rect);\n",
        )
        .with_file(
            "src/use.cpp",
            "import geometry;\ndouble f(Rect rect) {\n    return rect_area(rect);\n}\n",
        );
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session =
        Session::with_config(".", providers, WatchFilter::new("."), CompilerConfig::new());
    // **All four are project files, and the test therefore documents rather than pins the naming convention** — the
    // scanner's unit index already holds a partition the project has read, so it would find it whatever the candidate
    // names are. The convention itself is measured on the real project by `tests/partition_probe.rs` (partition files
    // invisible before the `_` spelling was added, visible after), and a fixture that reproduces it needs the scanner
    // to read a file the project has not — which this fixture's provider could not be made to do (the attempt is in
    // `docs/worklog.md`).
    session.add_project_files([
        std::path::PathBuf::from("src/geometry.cppm"),
        std::path::PathBuf::from("src/geometry_shapes.cppm"),
        std::path::PathBuf::from("src/geometry_area.cppm"),
        std::path::PathBuf::from("src/use.cpp"),
    ]);
    session.want_cooked_reading(Path::new("src/use.cpp"));
    session.index_everything();

    let use_file = Path::new("src/use.cpp");
    let rect = session.index().definition("Rect", use_file);
    assert!(
        rect.clone()
            .value()
            .and_then(|found| session.definition_path(&found))
            .is_some_and(|path| path.ends_with("geometry_shapes.cppm")),
        "`Rect` comes from the `:shapes` partition: {rect:?}"
    );
    let area = session.index().definition("rect_area", use_file);
    assert!(
        area.clone()
            .value()
            .and_then(|found| session.definition_path(&found))
            .is_some_and(|path| path.ends_with("geometry_area.cppm")),
        "`rect_area` comes from the `:area` partition: {area:?}"
    );

    // And the partitions are part of the module's visibility, not merely readable by name.
    let visible: Vec<String> = session
        .index()
        .visible_files(use_file)
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    assert!(
        visible
            .iter()
            .any(|path| path.ends_with("geometry_shapes.cppm")),
        "the partition file is in the importer's view: {visible:?}"
    );
}

/// **Exported `using` declarations expose the declarations they stand for, not the whole
/// header.** `nlohmann/json.cppm` exports `basic_json` and its alias `json` from
/// `namespace nlohmann { inline namespace <abi> { ... } }` with an `export` in front of a
/// macro that opens those namespaces. An importer uses the alias as a type, asks for its
/// members, and asks for the class's static members with `json::`; every one of those queries
/// needs the target declaration, while the header's other names must stay unwritable.
#[test]
fn an_exported_using_declaration_exposes_its_target_and_not_the_whole_header() {
    use cpp_code_analysis::{OpenDocuments, SessionFiles, WatchFilter};

    let consumer = "import jsonlib;\n\
                    using nlohmann::json;\n\
                    void f() {\n\
                        json value;\n\
                        value.parse();\n\
                        json::build();\n\
                    }\n";
    let files = MemoryFiles::new()
        .with_file(
            "jsonlib.cppm",
            "module;\n\
             #include \"defs.h\"\n\
             export module jsonlib;\n\
             export\n\
             OPEN\n\
             using NAMESPACE::basic_json;\n\
             using NAMESPACE::json;\n\
             CLOSE\n",
        )
        .with_file(
            "defs.h",
            "#define ABI json_abi_v3_12\n\
             #define NAMESPACE nlohmann::ABI\n\
             #define OPEN namespace nlohmann { inline namespace ABI {\n\
             #define CLOSE } }\n\
             namespace nlohmann { inline namespace ABI {\n\
             struct basic_json {\n\
                 void parse();\n\
                 static void build();\n\
             };\n\
             using json = basic_json;\n\
             int hidden_in_the_header;\n\
             } }\n",
        )
        .with_file("main.cpp", consumer);

    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        ".",
        providers,
        WatchFilter::new("."),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from("jsonlib.cppm"),
        std::path::PathBuf::from("defs.h"),
        std::path::PathBuf::from("main.cpp"),
    ]);
    session.did_open("main.cpp", consumer);
    session.index_everything();
    let _ = session.queue_the_modules_the_open_files_import();
    while session.pending_units() > 0 {
        let _ = session.read_a_looked_at_unit();
    }
    session.index_everything();
    while session.pending_work() > 0 {
        session.advance(64);
    }

    for name in ["nlohmann::json", "nlohmann::basic_json"] {
        assert!(
            matches!(
                session.index().definition(name, Path::new("main.cpp")),
                Known::Yes(_)
            ),
            "the exported target `{name}` is visible to an importer"
        );
    }
    assert!(
        !matches!(
            session
                .index()
                .definition("nlohmann::hidden_in_the_header", Path::new("main.cpp")),
            Known::Yes(_)
        ),
        "a name in the same header that the module did not re-export stays hidden"
    );

    let view = session
        .view_of_the_rendering_now(Path::new("main.cpp"))
        .expect("the consumer has a view");
    let member_at = consumer.find("value.parse").expect("the fixture") + "value.".len();
    let member = session.member_completions(&view, file::coordinates::FileOffset::new(member_at));
    let Known::Yes(member) = member else {
        panic!("the alias's members must be answered: {member:?}");
    };
    let names: Vec<String> = member
        .members
        .members
        .iter()
        .map(|member| session.index().member_name(member))
        .collect();
    assert!(
        names.iter().any(|name| name == "parse"),
        "the class the alias names must supply its member: {names:?}"
    );

    let static_at = consumer.find("json::build").expect("the fixture") + "json::".len();
    let offered = session.completions(&view, file::coordinates::FileOffset::new(static_at));
    let labels: Vec<&str> = offered
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert!(
        labels.contains(&"build"),
        "`json::` must offer the class's static member: {labels:?}"
    );
}

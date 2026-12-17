use super::fixtures::Memory;
use crate::ModuleGraphTarget;
use crate::file::paths::MemoryFiles;
use std::path::Path;

#[test]
pub(crate) fn a_module_graph_reads_units_and_resolved_edges_from_summaries() {
    let files = MemoryFiles::new()
        .with_file(
            "/p/m.cppm",
            "export module m;\nexport import :part;\nimport other;\n",
        )
        .with_file(
            "/p/m-part.cppm",
            "export module m:part;\nexport int part();\n",
        )
        .with_file("/p/other.cppm", "export module other;\n")
        .with_file("/p/use.cpp", "import m;\nimport \"local.h\";\n")
        .with_file("/p/local.h", "int local();\n");
    let fixture = Memory::new("module-graph", &files);
    let mut session = fixture.session();
    session.add_project_files([
        std::path::PathBuf::from("/p/m.cppm"),
        std::path::PathBuf::from("/p/m-part.cppm"),
        std::path::PathBuf::from("/p/other.cppm"),
        std::path::PathBuf::from("/p/use.cpp"),
        std::path::PathBuf::from("/p/local.h"),
    ]);
    session.index_everything();

    let graph = session.module_graph();
    assert!(graph.is_complete(), "{graph:?}");

    let interface = graph
        .files
        .iter()
        .find(|file| file.file.ends_with("m.cppm"))
        .expect("the interface is a node");
    assert_eq!(interface.module.as_deref(), Some("m"));
    assert!(interface.is_interface);
    assert!(
        interface.dependencies.iter().any(|dependency| matches!(
            &dependency.target,
            ModuleGraphTarget::Partition { resolved }
                if resolved.ends_with(Path::new("m-part.cppm"))
        ) && dependency.is_reexport),
        "the exported partition edge is resolved and re-exported: {:?}",
        interface.dependencies
    );
    assert!(
        interface.dependencies.iter().any(|dependency| matches!(
            &dependency.target,
            ModuleGraphTarget::Module { name, resolved }
                if &**name == "other"
                    && resolved
                        .as_deref()
                        .is_some_and(|path| path.ends_with(Path::new("other.cppm")))
        )),
        "the named module import resolves to its interface unit: {:?}",
        interface.dependencies
    );

    let importer = graph
        .files
        .iter()
        .find(|file| file.file.ends_with("use.cpp"))
        .expect("the plain importer is a node");
    assert_eq!(importer.module, None);
    assert!(
        importer.dependencies.iter().any(|dependency| matches!(
            &dependency.target,
            ModuleGraphTarget::Module { resolved, .. }
                if resolved
                    .as_deref()
                    .is_some_and(|path| path.ends_with(Path::new("m.cppm")))
        )),
        "the primary module import resolves: {:?}",
        importer.dependencies
    );
    assert!(
        importer.dependencies.iter().any(|dependency| matches!(
            &dependency.target,
            ModuleGraphTarget::HeaderUnit { resolved }
                if resolved.ends_with(Path::new("local.h"))
        )),
        "the header unit resolves to its header: {:?}",
        importer.dependencies
    );
}

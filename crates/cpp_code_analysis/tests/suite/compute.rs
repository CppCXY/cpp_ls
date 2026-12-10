//! **The executor is invisible to the answer**: a wave prepared on a pool commits the same index as a wave prepared
//! inline.
//!
//! Every other test in this crate runs on `Compute::inline` (the session's default), which means the parallel path
//! would otherwise only be exercised by the server. This is the one test that gives a session a real pool — two
//! workers, the same stack the server uses — and asks it to index a project whose header is only reachable through
//! the closure walk `prepare_closure` performs.

use std::path::PathBuf;

use cpp_code_analysis::compute::{Compute, DEFAULT_STACK_BYTES};
use cpp_code_analysis::{
    CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
};

const HEADER: &str = "\
#pragma once
struct Widget {
    int value;
};
inline int size_of(const Widget& widget) { return widget.value; }
";

const MAIN: &str = "\
#include \"h.h\"
int main() {
    Widget widget{1};
    return size_of(widget);
}
";

fn indexed(compute: Compute) -> Session<MemoryFiles> {
    let memory = MemoryFiles::new()
        .with_file("/p/h.h", HEADER)
        .with_file("/p/main.cpp", MAIN);
    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::default(),
    )
    .with_compute(compute);
    session.add_project_files([PathBuf::from("/p/main.cpp")]);
    let indexed = session.index_everything();
    assert!(indexed > 0, "the project is not empty: {indexed}");
    session
}

#[test]
fn a_wave_on_a_pool_commits_the_index_inline_builds() {
    let inline = indexed(Compute::inline());
    let pooled = indexed(Compute::pool(2, DEFAULT_STACK_BYTES));
    assert_eq!(pooled.compute().workers(), 2);

    let inline_report = inline.memory_report();
    let pooled_report = pooled.memory_report();
    assert_eq!(
        inline_report.summaries, pooled_report.summaries,
        "the wave prepared a different set of files"
    );
    assert_eq!(
        inline_report.declarations, pooled_report.declarations,
        "the same files produced a different declaration count"
    );
    assert_eq!(
        inline_report.cooked_files, pooled_report.cooked_files,
        "the same files produced a different number of cooked readings"
    );
    assert!(
        inline_report.summaries >= 2,
        "the header was reached through the include: {} summaries",
        inline_report.summaries
    );
}

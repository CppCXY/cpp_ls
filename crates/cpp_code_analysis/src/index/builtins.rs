//! Compiler-supplied function declarations, parsed through the ordinary indexer.
//!
//! The source of truth is the vendor header fragments in `cpp_toolchain::builtins`. This module deliberately does
//! not invent a second C signature parser: every prototype is read by the same C/C++ parser and lowered to the same
//! `DeclFact`/`ComputedType` representation as a real header. The resulting catalog is separate from the project
//! index because an implementation-defined declaration is visible without an `#include` and has no source location a
//! client can open.

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use cpp_parser::{CppParser, Dialect, ParserConfig};
use cpp_toolchain::{MemoryFiles, builtin_header_path, builtin_header_sources, target_is_x86};

use crate::cache::SummaryKey;
use crate::index::types::ComputedType;
use crate::{CompilerConfig, DeclFact, DeclKind, FileIndexer};

/// One declaration from an implicit compiler header.
#[derive(Debug, Clone)]
pub(crate) struct BuiltinFunction {
    pub(crate) fact: DeclFact,
    pub(crate) returns: ComputedType,
    pub(crate) parameter_types: Box<[ComputedType]>,
    pub(crate) required_arguments: usize,
    pub(crate) variadic: bool,
}

impl BuiltinFunction {
    pub(crate) fn accepts_argument_count(&self, count: usize) -> bool {
        debug_assert_eq!(self.required_arguments, self.parameter_types.len());
        if self.variadic {
            count >= self.required_arguments
        } else {
            count == self.required_arguments
        }
    }
}

/// The immutable per-dialect directory of compiler-supplied declarations.
#[derive(Debug)]
pub(crate) struct BuiltinCatalog {
    by_name: HashMap<Box<str>, Box<[BuiltinFunction]>>,
}

impl BuiltinCatalog {
    fn load(dialect: Dialect, target: Option<&str>) -> Self {
        let source = builtin_header_sources(dialect, target).join("\n");
        let path = Path::new(builtin_header_path(dialect));
        let mut config = CompilerConfig::default().with_dialect(dialect);
        if let Some(target) = target {
            config = config.with_target(target);
        }
        let parser_config = ParserConfig::default()
            .with_dialect(dialect)
            .with_language(config.language_for(path));
        let tree = CppParser::parse(&source, parser_config);

        assert!(
            tree.get_errors().is_empty() && tree.unbalanced_events() == 0,
            "the bundled builtin declarations for {dialect:?} must parse cleanly: {:?}",
            tree.get_errors()
        );

        let files = MemoryFiles::new();
        let summary = FileIndexer::new(&files, &config).index_tree(
            path,
            &source,
            &tree,
            SummaryKey::new(0, 0),
            false,
        );

        let mut by_name: HashMap<Box<str>, Vec<BuiltinFunction>> = HashMap::new();
        for fact in summary
            .declarations
            .iter()
            .filter(|fact| fact.kind == DeclKind::Function)
        {
            assert!(
                fact.clean,
                "the bundled builtin declaration `{}` is not clean",
                fact.name
            );
            let returns = fact
                .returns
                .as_computed()
                .unwrap_or_else(|| panic!("builtin `{}` has no return type", fact.name));
            let parameters = summary.parameters.parameters(fact.parameters);
            let mut parameter_types: Box<[ComputedType]> = parameters
                .iter()
                .map(|parameter| {
                    parameter.type_of.as_computed().unwrap_or_else(|| {
                        panic!("a parameter of builtin `{}` has no type", fact.name)
                    })
                })
                .collect();
            // C++'s parser keeps the C spelling `(void)` as a parameter node. Semantically it is a zero-argument
            // function; carrying it as one argument would make every `__rdtsc()`-style probe fail arity matching.
            if parameter_types.len() == 1 && parameter_types[0].to_string() == "void" {
                parameter_types = Box::new([]);
            }
            let variadic = fact.variadic_parameters;
            by_name
                .entry(fact.name.as_str().into())
                .or_default()
                .push(BuiltinFunction {
                    fact: fact.clone(),
                    returns,
                    required_arguments: parameter_types.len(),
                    parameter_types,
                    variadic,
                });
        }

        assert!(
            !by_name.is_empty(),
            "the bundled builtin header for {dialect:?} declared no functions"
        );
        BuiltinCatalog {
            by_name: by_name
                .into_iter()
                .map(|(name, functions)| (name, functions.into_boxed_slice()))
                .collect(),
        }
    }

    pub(crate) fn declaration(
        &self,
        name: &str,
        argument_count: Option<usize>,
    ) -> Option<&BuiltinFunction> {
        let candidates = self.by_name.get(name)?;
        if let Some(argument_count) = argument_count {
            return candidates
                .iter()
                .find(|candidate| candidate.accepts_argument_count(argument_count));
        }
        candidates.first()
    }

    pub(crate) fn is_known(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }
}

static GNU: OnceLock<BuiltinCatalog> = OnceLock::new();
static CLANG: OnceLock<BuiltinCatalog> = OnceLock::new();
static MSVC: OnceLock<BuiltinCatalog> = OnceLock::new();
static MSVC_X86: OnceLock<BuiltinCatalog> = OnceLock::new();
static CLANG_CL: OnceLock<BuiltinCatalog> = OnceLock::new();
static CLANG_CL_X86: OnceLock<BuiltinCatalog> = OnceLock::new();

pub(crate) fn catalog_for(dialect: Dialect, target: Option<&str>) -> &'static BuiltinCatalog {
    match dialect {
        Dialect::Gnu => GNU.get_or_init(|| BuiltinCatalog::load(Dialect::Gnu, target)),
        Dialect::Clang => CLANG.get_or_init(|| BuiltinCatalog::load(Dialect::Clang, target)),
        Dialect::Msvc if target_is_x86(target) => {
            MSVC_X86.get_or_init(|| BuiltinCatalog::load(Dialect::Msvc, Some("x86_64")))
        }
        Dialect::Msvc => MSVC.get_or_init(|| BuiltinCatalog::load(Dialect::Msvc, Some("aarch64"))),
        Dialect::ClangCl if target_is_x86(target) => {
            CLANG_CL_X86.get_or_init(|| BuiltinCatalog::load(Dialect::ClangCl, Some("x86_64")))
        }
        Dialect::ClangCl => {
            CLANG_CL.get_or_init(|| BuiltinCatalog::load(Dialect::ClangCl, Some("aarch64")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::catalog_for;
    use cpp_parser::Dialect;

    #[test]
    fn the_bundled_headers_are_parsed_into_typed_declarations() {
        for dialect in [
            Dialect::Gnu,
            Dialect::Clang,
            Dialect::Msvc,
            Dialect::ClangCl,
        ] {
            let catalog = catalog_for(
                dialect,
                Some(if matches!(dialect, Dialect::Msvc | Dialect::ClangCl) {
                    "x86_64"
                } else {
                    "unknown"
                }),
            );
            assert!(!catalog.by_name.is_empty(), "{dialect:?}");
            assert!(
                catalog
                    .by_name
                    .values()
                    .all(|overloads| overloads.iter().all(|builtin| {
                        !builtin.parameter_types.is_empty() || builtin.required_arguments == 0
                    })),
                "{dialect:?}"
            );
        }
    }

    #[test]
    fn the_catalog_keeps_vendor_specific_return_types() {
        let gnu = catalog_for(Dialect::Gnu, None);
        assert_eq!(
            gnu.declaration("__builtin_clz", Some(1))
                .expect("__builtin_clz")
                .returns
                .to_string(),
            "int"
        );
        assert!(
            gnu.declaration("__builtin_clz", Some(0)).is_none(),
            "arity must be part of builtin selection"
        );
        let msvc = catalog_for(Dialect::Msvc, Some("x86_64-pc-windows-msvc"));
        assert_eq!(
            msvc.declaration("_rotl", Some(2))
                .expect("_rotl")
                .returns
                .to_string(),
            "unsigned int"
        );
        let rdtsc = msvc.declaration("__rdtsc", Some(0));
        assert!(
            rdtsc.is_some(),
            "__rdtsc missing; matching names: {:?}",
            msvc.by_name
                .keys()
                .filter(|name| name.contains("rd") || name.contains("tsc"))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            rdtsc.expect("__rdtsc").returns.to_string(),
            "unsigned __int64"
        );
        assert!(!gnu.is_known("_rotl"));
        assert!(!msvc.is_known("__builtin_clz"));
        assert!(catalog_for(Dialect::ClangCl, Some("x86_64-pc-windows-msvc")).is_known("_rotl"));
        assert!(
            catalog_for(Dialect::ClangCl, Some("x86_64-pc-windows-msvc")).is_known("__builtin_clz")
        );
        assert!(
            !catalog_for(Dialect::Msvc, Some("aarch64-pc-windows-msvc")).is_known("__rdtsc"),
            "the x86 clock intrinsic must not leak into an ARM target"
        );
    }
}

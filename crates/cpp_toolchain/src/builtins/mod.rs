//! Declarations the compiler supplies even when no project header names them.
//!
//! These are intentionally ordinary declaration-only headers. The analysis layer parses them with its normal
//! C/C++ parser instead of maintaining a second signature language: a type written here follows the same
//! normalization, cache representation and vendor dialect as a type written in a real header.

use cpp_parser::Dialect;

pub const GNU_BUILTIN_HEADER: &str = include_str!("gnu.h");
pub const CLANG_BUILTIN_HEADER: &str = include_str!("clang.h");
pub const MSVC_BUILTIN_HEADER: &str = include_str!("msvc.h");
pub const MSVC_X86_BUILTIN_HEADER: &str = include_str!("msvc_x86.h");

const GCC_SOURCES: &[&str] = &[GNU_BUILTIN_HEADER];
const CLANG_SOURCES: &[&str] = &[GNU_BUILTIN_HEADER, CLANG_BUILTIN_HEADER];
const MSVC_SOURCES: &[&str] = &[MSVC_BUILTIN_HEADER];
const MSVC_X86_SOURCES: &[&str] = &[MSVC_BUILTIN_HEADER, MSVC_X86_BUILTIN_HEADER];
const CLANG_CL_SOURCES: &[&str] = &[
    GNU_BUILTIN_HEADER,
    CLANG_BUILTIN_HEADER,
    MSVC_BUILTIN_HEADER,
];
const CLANG_CL_X86_SOURCES: &[&str] = &[
    GNU_BUILTIN_HEADER,
    CLANG_BUILTIN_HEADER,
    MSVC_BUILTIN_HEADER,
    MSVC_X86_BUILTIN_HEADER,
];

/// The implicit declaration-header fragments for one compiler mode.
///
/// `clang-cl` is a union because Clang's backend accepts GNU-compatible spellings as well as its own and MSVC's
/// intrinsics. The dialect still decides ambiguous reserved spellings, such as `__int128` versus `__int64`.
pub fn builtin_header_sources(dialect: Dialect, target: Option<&str>) -> &'static [&'static str] {
    let x86 = target_is_x86(target);
    match dialect {
        Dialect::Gnu => GCC_SOURCES,
        Dialect::Clang => CLANG_SOURCES,
        Dialect::Msvc if x86 => MSVC_X86_SOURCES,
        Dialect::Msvc => MSVC_SOURCES,
        Dialect::ClangCl if x86 => CLANG_CL_X86_SOURCES,
        Dialect::ClangCl => CLANG_CL_SOURCES,
    }
}

/// Whether the explicitly named target is an x86-family target.
///
/// With no target statement the compiler's default is the server machine's native compiler target, so the host
/// architecture is the least surprising answer. An explicit cross target always wins.
pub fn target_is_x86(target: Option<&str>) -> bool {
    let Some(target) = target else {
        // Unknown is deliberately not host: the compiler can be a cross compiler while the language server runs
        // on x86. A discovered `_M_X64`/`__x86_64__` marker can opt the session into the x86 fragment.
        return false;
    };
    let target = target.to_ascii_lowercase();
    target.contains("x86")
        || target.contains("i386")
        || target.contains("i486")
        || target.contains("i586")
        || target.contains("i686")
        || target.contains("amd64")
        || target.contains("x64")
        || target == "-m32"
        || target == "-m64"
}

/// A stable diagnostic/source label, used only for reporting an error in the bundled declaration headers.
pub fn builtin_header_path(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Gnu => "cppls-builtin://gcc.h",
        Dialect::Clang => "cppls-builtin://clang.h",
        Dialect::Msvc => "cppls-builtin://msvc.h",
        Dialect::ClangCl => "cppls-builtin://clang-cl.h",
    }
}

#[cfg(test)]
mod tests {
    use super::builtin_header_sources;
    use cpp_parser::Dialect;

    #[test]
    fn every_dialect_has_implicit_builtin_declarations() {
        for dialect in [
            Dialect::Gnu,
            Dialect::Clang,
            Dialect::Msvc,
            Dialect::ClangCl,
        ] {
            assert!(
                builtin_header_sources(dialect, Some("x86_64-pc-windows-msvc"))
                    .iter()
                    .all(|source| !source.trim().is_empty())
            );
        }

        assert!(
            builtin_header_sources(Dialect::Msvc, Some("aarch64-pc-windows-msvc"))
                .iter()
                .all(|source| !source.contains("__rdtsc"))
        );
    }
}

import importlib.util
import pathlib
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location("short_paths", pathlib.Path(__file__).with_name("short_paths.py"))
short_paths = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(short_paths)

CRATES = ["cpp_parser", "cpp_code_analysis"]
PATTERN = short_paths.path_pattern(CRATES)

# **Every shape the rule has an opinion about, in one file.**
SOURCE = """//! [`crate::DocThing`] stays a rustdoc link.
use crate::{Known, config::{AlignConfig, CommentConfig}};
use cpp_parser::LexerConfig;
pub(crate) use crate::Existing;
fn root() {
    let _ = crate::Known::Yes(());
    let _ = crate::module::Thing;
    let _ = cpp_parser::SourceRange::new(0, 1);
    let _ = cpp_parser::LexerConfig::default();
    let _ = super::Compose::EXAMPLES;
    let _ = super::super::Compose::EXAMPLES;
    let _ = self::module::Thing;
    let _ = $crate::known::Thing;
}
#[cfg(test)] mod tests {
    fn test() {
        let _ = crate::module::Thing;
        let _ = cpp_parser::LexerConfig::default();
    }
}
mod elsewhere {
    mod config {}
}
macro_rules! definition {
    () => {
        let _ = crate::module::Thing;
        let _ = cpp_parser::LexerConfig::default();
    };
}
"""


def occurrences(text: str):
    """The (line, root, segment) triples the check reports for one file's text."""
    with tempfile.TemporaryDirectory() as directory:
        path = pathlib.Path(directory, "lib.rs")
        path.write_text(text, encoding="utf-8")
        _text, _lines, found = short_paths.file_info(path, PATTERN)
        return [(no, root, segment) for no, _column, root, segment, _scope in found]


class TheRuleTest(unittest.TestCase):
    def test_every_root_is_reported_in_code_only(self):
        self.assertEqual(
            [
                (7, "crate::", "module"),
                (8, "cpp_parser::", "SourceRange"),
                (10, "super::", "Compose"),
                (11, "super::super::", "Compose"),
                (12, "self::", "module"),
                (17, "crate::", "module"),
                (18, "cpp_parser::", "LexerConfig"),
            ],
            occurrences(SOURCE),
            "the `use` lines, the doc link, the macro body, `$crate`, and the names already in "
            "scope (`Known` and `LexerConfig` at the file root) are not occurrences; the "
            "`LexerConfig` inside `mod tests` is, because that scope does not inherit the root's "
            "import",
        )

    def test_a_scope_does_not_inherit_the_outer_ones_imports(self):
        # `LexerConfig` is imported at the file root; `mod tests` does not inherit it, so the path
        # inside the test module is the script's case (rustc would not flag it either).
        self.assertIn((17, "crate::", "module"), occurrences(SOURCE))
        text = "use cpp_parser::LexerConfig;\nmod tests {\n    fn t() { let _ = cpp_parser::LexerConfig::default(); }\n}\n"
        self.assertEqual([(3, "cpp_parser::", "LexerConfig")], occurrences(text))

    def test_an_inner_scope_does_not_lend_the_outer_one_its_import(self):
        # **The other direction, and the one that was wrong.** The file scope's own imports are the ones at column
        # zero; a name imported inside `mod tests` (or inside one function) says nothing about the file root. The
        # check used to accept any `use` in the file for the file scope — the whitespace test on `line[:0]` was
        # vacuous at indent zero — so a name imported only in an inner scope silenced the rule for everything above
        # it, and 162 occurrences across the workspace were invisible to it.
        inside_a_module = """fn root() {
    let _ = cpp_parser::LexerConfig::default();
}
mod tests {
    use cpp_parser::LexerConfig;
    fn t() { let _ = LexerConfig::default(); }
}
"""
        self.assertEqual([(2, "cpp_parser::", "LexerConfig")], occurrences(inside_a_module))
        inside_a_function = """fn root() {
    let _ = cpp_parser::LexerConfig::default();
}
fn other() {
    use cpp_parser::LexerConfig;
    let _ = LexerConfig::default();
}
"""
        self.assertEqual([(2, "cpp_parser::", "LexerConfig")], occurrences(inside_a_function))
        # …and the inner scope still sees its own: shortening the path inside `mod tests` is what the rule asks.
        shortened_inside = """mod tests {
    use cpp_parser::LexerConfig;
    fn t() { let _ = LexerConfig::default(); }
}
"""
        self.assertEqual([], occurrences(shortened_inside))

    def test_a_clean_file_has_no_occurrence(self):
        clean = """//! [`crate::DocThing`] is a link.
use crate::{Known, module};
use cpp_parser::{LexerConfig, SourceRange};
fn root() {
    let _ = Known::Yes(());
    let _ = module::Thing;
    let _ = LexerConfig::default();
    let _ = SourceRange::new(0, 1);
    let _ = $crate::known::Thing;
}
macro_rules! definition {
    () => { let _ = crate::module::Thing; };
}
"""
        self.assertEqual([], occurrences(clean))

    def test_check_exits_non_zero_only_when_something_is_reported(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            good = root / "good.rs"
            bad = root / "bad.rs"
            good.write_text("fn f() { let _ = crate::module::Thing; }\n", encoding="utf-8")
            bad.write_text("use crate::module;\nfn f() { let _ = module::Thing; }\n", encoding="utf-8")
            self.assertEqual(0, short_paths.check([bad], CRATES))
            self.assertEqual(1, short_paths.check([good], CRATES))

    def test_the_workspace_crates_are_discovered_from_the_manifests(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            (root / "crates" / "cpp_parser").mkdir(parents=True)
            (root / "crates" / "cpp_parser" / "Cargo.toml").write_text(
                '[package]\nname = "cpp_parser"\nversion = "0.1.0"\n', encoding="utf-8"
            )
            self.assertEqual(["cpp_parser"], short_paths.workspace_crates(root))


class TheFixTest(unittest.TestCase):
    def fix(self, text: str) -> str:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = pathlib.Path(directory.name, "lib.rs")
        path.write_text(text, encoding="utf-8")
        self.assertEqual(0, short_paths.fix([path], CRATES, verify=False))
        return path.read_text(encoding="utf-8")

    def test_fix_imports_each_root_and_never_edits_a_use_or_a_macro(self):
        text = self.fix(SOURCE)
        self.assertIn("use crate::module;", text)
        self.assertIn("use cpp_parser::SourceRange;", text)
        self.assertIn("let _ = module::Thing;", text)
        self.assertIn("let _ = SourceRange::new(0, 1);", text)
        self.assertNotIn("self::module", text)
        self.assertIn("[`crate::DocThing`]", text)
        # The two `Compose` paths want one name in one scope — an alias is a naming decision, so the
        # fixer reports them and leaves both alone rather than importing one twice.
        self.assertIn("let _ = super::Compose::EXAMPLES;", text)
        self.assertIn("let _ = super::super::Compose::EXAMPLES;", text)
        self.assertNotIn("use super::", text)
        # A macro body is not code the rewrite may touch, and `use` lines are never edited.
        self.assertIn(
            "macro_rules! definition {\n    () => {\n        let _ = crate::module::Thing;\n        "
            "let _ = cpp_parser::LexerConfig::default();",
            text,
        )
        self.assertIn("use cpp_parser::LexerConfig;\n", text)
        # The nested module gets its own import: the root's is not in scope there.
        self.assertIn("mod tests {\n    use cpp_parser::LexerConfig;\n    use crate::module;\n", text)

    def test_fix_leaves_a_file_that_only_has_allowed_spellings_alone(self):
        clean = "use crate::module;\nfn f() { let _ = module::Thing; }\n"
        self.assertEqual(clean, self.fix(clean))


if __name__ == "__main__":
    unittest.main()

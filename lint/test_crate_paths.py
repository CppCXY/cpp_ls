import importlib.util
import pathlib
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location("crate_paths", pathlib.Path(__file__).with_name("crate_paths.py"))
crate_paths = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(crate_paths)

# **Every shape the rule has an opinion about, in one file**: a doc link and `use` declarations
# (allowed), code (reported), a macro body and `$crate` (not this rule's), and a nested module.
SOURCE = """//! [`crate::DocThing`] stays a rustdoc link.
use crate::{Known, config::{AlignConfig, CommentConfig}};
pub(crate) use crate::Existing;
fn root() {
    let _ = crate::Known::Yes(());
    let _ = crate::module::Thing;
    let _ = crate::config::Thing;
}
#[cfg(test)] mod tests {
    fn test() {
        let _ = crate::module::Thing;
    }
}
mod elsewhere {
    mod config {}
}
macro_rules! definition {
    () => {
        let _ = crate::module::Thing;
        let _ = $crate::known::Thing;
    };
}
"""


def occurrences(text: str):
    """The (line, first segment) pairs the check reports for one file's text."""
    with tempfile.TemporaryDirectory() as directory:
        path = pathlib.Path(directory, "lib.rs")
        path.write_text(text, encoding="utf-8")
        _text, _lines, found = crate_paths.file_info(path)
        return [(no, segment) for no, _column, segment, _scope in found]


class TheRuleTest(unittest.TestCase):
    def test_check_reports_code_and_ignores_use_docs_macros_and_dollar_crate(self):
        self.assertEqual(
            [(5, "Known"), (6, "module"), (7, "config"), (11, "module")],
            occurrences(SOURCE),
            "the `use` lines, the doc link, the macro body and `$crate` are not occurrences",
        )

    def test_a_clean_file_has_no_occurrence(self):
        clean = """//! [`crate::DocThing`] is a link.
use crate::{Known, module};
pub(crate) use crate::Existing;
fn root() {
    let _ = Known::Yes(());
    let _ = module::Thing;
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
            self.assertEqual(0, crate_paths.check([bad]))
            self.assertEqual(1, crate_paths.check([good]))

    def test_fix_skips_macros_and_puts_imports_in_test_scope(self):
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory, "lib.rs")
            path.write_text(SOURCE, encoding="utf-8")
            self.assertEqual(0, crate_paths.fix([path], verify=False))
            text = path.read_text(encoding="utf-8")
            self.assertIn("[`crate::DocThing`]", text)
            self.assertIn("use crate::module;", text)
            self.assertIn("use crate::config;", text)
            self.assertNotIn("use crate::config::{", text)
            self.assertIn("mod tests {\n    use crate::module;", text)
            self.assertIn("macro_rules! definition {\n    () => {\n        let _ = crate::module::Thing;", text)
            self.assertEqual(2, text.count("use crate::module;"))
            self.assertEqual(0, text.count("use crate::Known;"))
            self.assertIn("pub(crate) use crate::Existing;", text)

    def test_fix_leaves_a_file_that_only_has_allowed_spellings_alone(self):
        clean = "use crate::module;\nfn f() { let _ = module::Thing; }\n"
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory, "lib.rs")
            path.write_text(clean, encoding="utf-8")
            self.assertEqual(0, crate_paths.fix([path], verify=False))
            self.assertEqual(clean, path.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()

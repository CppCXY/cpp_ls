//! **How a type is fitted into a popup or an inline hint.**
//!
//! A C++ type can be a page long: `std::ranges::take_view<std::ranges::drop_view<…>>` nests one adapter per line of
//! a pipeline. Two places draw a type and each has a different amount of room:
//!
//! - an **inlay hint** is inline code, so it must stay short — rust-analyzer's answer to the same problem is to keep
//!   the outer type and replace the argument list with `…`, and that is [`abbreviated`];
//! - a **hover code block** can be several lines, so it is not shortened but **wrapped** at generic boundaries —
//!   [`wrapped`] keeps every argument and indents the nesting, which is what a reader needs when the question is
//!   "what exactly is this type?".
//!
//! Both are display only. Nothing here parses a type for meaning, and neither function changes a byte inside an
//! identifier: the cut is always at `<`, `>` or `,` in the type's own spelling.

/// **The outer type, with its argument list replaced by `…`.** `std::ranges::take_view<…>` for the pipeline type,
/// `take_view<…>&` when a reference is written around it. A type with no `<` is returned unchanged; the caller's
/// length budget is not this function's business.
pub fn abbreviated(type_text: &str) -> String {
    let text = type_text.trim();
    let Some(open) = text.find('<') else {
        return text.to_string();
    };
    let Some(close) = matching_angle(text, open) else {
        return text.to_string();
    };
    let prefix = text[..open].trim_end();
    let suffix = &text[close + 1..];
    // **The outer name, not its namespace**, but **the qualifiers stay**: `const` changes what the value may be
    // used for, and it is short enough to keep. The namespace is the part the header the hint sits in already says.
    let (qualifiers, named) = split_qualifiers(prefix);
    let name = named
        .rsplit("::")
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(named);
    format!("{qualifiers}{name}<…>{suffix}")
}

/// **A declaration line broken at generic boundaries until every line fits `width`.**
///
/// The first generic argument list is the outer type's; the recursion is what makes each nested adapter its own
/// indented line. Text after the outermost `>` — the variable's name, `&`, `const` — stays on the closing line.
/// A line that already fits is returned unchanged, so this is safe to call on every declaration.
pub fn wrapped(line: &str, width: usize) -> String {
    if width == 0 || line.chars().count() <= width || !line.contains('<') {
        return line.to_string();
    }
    let mut lines = Vec::new();
    wrap_into(line.trim_start(), 0, width, &mut lines);
    lines.join("\n")
}

fn wrap_into(text: &str, level: usize, width: usize, out: &mut Vec<String>) {
    let indent = "  ".repeat(level);
    if text.chars().count() + indent.len() <= width {
        out.push(format!("{indent}{text}"));
        return;
    }
    let Some(open) = text.find('<') else {
        out.push(format!("{indent}{text}"));
        return;
    };
    let Some(close) = matching_angle(text, open) else {
        out.push(format!("{indent}{text}"));
        return;
    };
    let prefix = &text[..open];
    let inner = &text[open + 1..close];
    let suffix = &text[close + 1..];
    if inner.trim().is_empty() {
        out.push(format!("{indent}{text}"));
        return;
    }
    out.push(format!("{indent}{prefix}<"));
    let arguments = split_arguments(inner);
    for (at, argument) in arguments.iter().enumerate() {
        wrap_into(argument.trim(), level + 1, width, out);
        if at + 1 < arguments.len()
            && let Some(last) = out.last_mut()
        {
            last.push(',');
        }
    }
    out.push(format!("{indent}>{suffix}"));
}

/// The leading `const`/`volatile` words, and the type name after them.
fn split_qualifiers(prefix: &str) -> (&str, &str) {
    let mut rest = prefix;
    let mut qualifiers = 0usize;
    for qualifier in ["const ", "volatile "] {
        while let Some(after) = rest.strip_prefix(qualifier) {
            qualifiers += qualifier.len();
            rest = after;
        }
    }
    (&prefix[..qualifiers], rest)
}

/// The index of the `>` that closes the `<` at `open`, counting nested angle brackets only.
fn matching_angle(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, character) in text[open..].char_indices() {
        match character {
            '<' => depth += 1,
            '>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(open + offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// Split an argument list at its own top-level commas. Parentheses keep their commas (`function<int(int, int)>`),
/// and so do nested template argument lists.
fn split_arguments(inner: &str) -> Vec<&str> {
    let mut arguments = Vec::new();
    let mut start = 0usize;
    let mut angles = 0usize;
    let mut parentheses = 0usize;
    for (at, character) in inner.char_indices() {
        match character {
            '<' => angles += 1,
            '>' => angles = angles.saturating_sub(1),
            '(' => parentheses += 1,
            ')' => parentheses = parentheses.saturating_sub(1),
            ',' if angles == 0 && parentheses == 0 => {
                arguments.push(&inner[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    arguments.push(&inner[start..]);
    arguments
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_abbreviated_type_keeps_the_outer_name_and_its_reference() {
        assert_eq!(
            abbreviated("std::ranges::take_view<std::ranges::drop_view<std::vector<int>>>&"),
            "take_view<…>&"
        );
        assert_eq!(abbreviated("std::vector<int>"), "vector<…>");
        assert_eq!(
            abbreviated("const std::vector<std::string>&"),
            "const vector<…>&"
        );
        assert_eq!(abbreviated("int"), "int");
    }

    #[test]
    fn a_long_type_wraps_at_its_generic_boundaries() {
        let line = "std::ranges::take_view<std::ranges::drop_view<std::ranges::reverse_view<std::vector<int>>>> view";
        let wrapped = wrapped(line, 48);
        assert!(wrapped.lines().count() > 1, "{wrapped}");
        assert!(wrapped.contains("take_view<"), "{wrapped}");
        assert!(
            wrapped.lines().all(|line| line.chars().count() <= 48),
            "{wrapped}"
        );
        assert!(wrapped.trim_end().ends_with("view"), "{wrapped}");
    }

    #[test]
    fn a_type_that_fits_is_not_touched() {
        assert_eq!(
            wrapped("std::vector<int> view", 80),
            "std::vector<int> view"
        );
    }

    /// The pipeline from the report: six adapters around a `ref_view<vector<int>>`.
    #[test]
    fn a_real_pipeline_type_wraps_every_level() {
        let line = "std::ranges::take_view<std::ranges::drop_view<std::ranges::reverse_view<std::ranges::transform_view<std::ranges::filter_view<std::ranges::ref_view<std::vector<int>>, (lambda)>, (lambda)>>>> view";
        let wrapped = wrapped(line, 72);
        assert!(
            wrapped.lines().count() > 6,
            "one line per adapter level: {wrapped}"
        );
        assert!(
            wrapped.lines().all(|line| line.chars().count() <= 72),
            "every line fits the popup: {wrapped}"
        );
        assert!(wrapped.trim_end().ends_with("view"), "{wrapped}");
    }
}

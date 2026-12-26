//! Indents of code and lists: what one step of indent is in this file, and what Enter carries to the new line.

/// One step of indent of a text: a tab, or so many spaces. Found from the file itself: the most frequent step between
/// the indents of neighbouring lines; a file indented with tabs gets a tab.
pub fn unit(text: &str) -> String {
    let mut tabs = 0usize;
    let mut spaced = 0usize;
    let mut steps = [0usize; 9];
    let mut previous = 0usize;
    for line in text.lines().take(20_000) {
        if line.trim().is_empty() {
            continue;
        }
        let lead: &str = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
        if lead.starts_with('\t') {
            tabs += 1;
            continue;
        }
        let spaces = lead.len();
        if spaces > 0 {
            spaced += 1;
        }
        let step = spaces.abs_diff(previous);
        if (2..=8).contains(&step) {
            steps[step] += 1;
        }
        previous = spaces;
    }
    if tabs > spaced {
        return "\t".into();
    }
    let best = (2..=8).max_by_key(|&step| (steps[step], step == 4)).filter(|&step| steps[step] > 0).unwrap_or(4);
    " ".repeat(best)
}

/// The indent at the start of a line.
pub fn leading(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// What Enter in code puts on the new line, given the line up to the cursor and after it:
/// `(before the cursor's new place, after it)`. After `{`, `(`, `[` the new line goes one step deeper; with the
/// closing bracket right after the cursor it moves to a line of its own under the opening one.
pub fn code_enter(before: &str, after: &str, unit: &str, colon_opens: bool) -> (String, String) {
    let indent = leading(before).to_owned();
    let trimmed = before.trim_end();
    let opens = trimmed.ends_with(['{', '(', '[']) || (colon_opens && trimmed.ends_with(':'));
    if !opens {
        return (indent, String::new());
    }
    let deeper = format!("{indent}{unit}");
    let closes = after.trim_start().starts_with(['}', ')', ']']);
    if closes { (deeper, format!("\n{indent}")) } else { (deeper, String::new()) }
}

/// A closing bracket typed at the start of a line takes one step of indent back. `Some(bytes to remove)`.
pub fn dedent_for_close(line_before_cursor: &str, unit: &str) -> Option<usize> {
    if line_before_cursor.is_empty() || !line_before_cursor.chars().all(|c| c == ' ' || c == '\t') {
        return None;
    }
    if line_before_cursor.ends_with('\t') {
        return Some(1);
    }
    let spaces = line_before_cursor.len() - line_before_cursor.trim_end_matches(' ').len();
    let step = if unit == "\t" { 4 } else { unit.len() };
    let remove = match spaces % step {
        0 => step.min(spaces),
        rest => rest,
    };
    (remove > 0).then_some(remove)
}

/// What Enter in Markdown carries to the new line: the indent and the mark of the list («- », «2. », «- [ ] »).
/// `None`: the line is an empty item, and Enter ends the list instead.
pub fn list_enter(line: &str) -> Option<String> {
    let indent = leading(line);
    let rest = &line[indent.len()..];
    let mark = if let Some(after) = rest.strip_prefix("- [ ] ").or_else(|| rest.strip_prefix("- [x] ")).or_else(|| rest.strip_prefix("- [X] ")) {
        Some(("- [ ] ".to_string(), after))
    } else if let Some(bullet) = ["- ", "* ", "+ "].iter().find(|bullet| rest.starts_with(**bullet)) {
        Some((bullet.to_string(), &rest[bullet.len()..]))
    } else if let Some(dot) = rest.find(['.', ')']).filter(|&dot| dot > 0 && dot <= 9 && rest[..dot].bytes().all(|b| b.is_ascii_digit()) && rest[dot + 1..].starts_with(' ')) {
        let number: u64 = rest[..dot].parse().unwrap_or(0);
        Some((format!("{}{} ", number + 1, &rest[dot..dot + 1]), &rest[dot + 2..]))
    } else if let Some(after) = rest.strip_prefix("> ") {
        Some(("> ".to_string(), after))
    } else {
        None
    };
    match mark {
        Some((_, after)) if after.trim().is_empty() => None,
        Some((mark, _)) => Some(format!("{indent}{mark}")),
        None => Some(String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_tells_its_indent() {
        assert_eq!(unit("fn a() {\n\tlet x = 1;\n\tif x {\n\t\ty();\n\t}\n}\n"), "\t");
        assert_eq!(unit("a:\n  b:\n    c: 1\n  d: 2\n"), "  ");
        assert_eq!(unit("def f():\n    return 1\n\nclass A:\n    def g(self):\n        pass\n"), "    ");
        assert_eq!(unit("no indent at all\n"), "    ");
    }

    #[test]
    fn enter_and_brackets() {
        assert_eq!(code_enter("    if x {", "", "    ", false), ("        ".into(), String::new()));
        assert_eq!(code_enter("\tcall(", ")", "\t", false), ("\t\t".into(), "\n\t".into()));
        assert_eq!(code_enter("  plain", "", "  ", false), ("  ".into(), String::new()));
        assert_eq!(code_enter("def f():", "", "    ", true), ("    ".into(), String::new()));
        assert_eq!(dedent_for_close("        ", "    "), Some(4));
        assert_eq!(dedent_for_close("\t\t", "\t"), Some(1));
        assert_eq!(dedent_for_close("  x", "    "), None);
    }

    #[test]
    fn enter_continues_lists() {
        assert_eq!(list_enter("- пункт").as_deref(), Some("- "));
        assert_eq!(list_enter("  9. девятый").as_deref(), Some("  10. "));
        assert_eq!(list_enter("3) три").as_deref(), Some("4) "));
        assert_eq!(list_enter("- [x] сделано").as_deref(), Some("- [ ] "));
        assert_eq!(list_enter("- "), None);
        assert_eq!(list_enter("текст").as_deref(), Some(""));
        assert_eq!(list_enter("> цитата").as_deref(), Some("> "));
    }
}

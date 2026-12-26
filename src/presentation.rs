//! What the notebook shows of a text in the line view: one row per line, styled (Markdown, highlighted code), except
//! the line being edited, which shows its source with all the marks.

use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag};
use slint::StyledText;

use crate::PreviewLine;
use crate::highlight::{Code, Palette};
use crate::text::languages;
use crate::text::markdown::{Mode, hidden_ranges};

/// Longer texts are edited as plain text: every line of the line view is an element of the window.
pub const LINE_LIMIT: usize = 4000;

#[derive(Clone, Copy, PartialEq)]
pub enum View {
    Markdown(Mode),
    Code(&'static str),
}

#[derive(Clone, PartialEq)]
pub struct Row {
    pub raw: String,
    markup: Option<String>,
    pub heading: i32,
    pub code_line: bool,
    /// Only marks (a code fence away from the cursor): not shown unless it is the line being edited.
    pub hidden: bool,
}

impl Row {
    /// A line just changed by an edit, before it is styled again.
    pub fn plain(raw: &str, heading: i32, code_line: bool) -> Self {
        Self { raw: raw.to_owned(), markup: None, heading, code_line, hidden: false }
    }

    pub fn render(&self) -> PreviewLine {
        let content = self
            .markup
            .as_deref()
            .and_then(|markup| StyledText::from_markdown(markup).ok())
            .unwrap_or_else(|| StyledText::from_plain_text(&self.raw));
        PreviewLine {
            content,
            raw: self.raw.as_str().into(),
            heading: self.heading,
            code_line: self.code_line,
            hidden: self.hidden,
        }
    }
}

/// Where each line of `text` is, without its `\n`; a text ending with `\n` has an empty last line.
pub fn spans(text: &str) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut start = 0;
    for (index, _) in text.match_indices('\n') {
        spans.push(start..index);
        start = index + 1;
    }
    spans.push(start..text.len());
    spans
}

/// The rows of `text`; `active`: the line being edited.
pub fn rows(text: &str, view: View, active: Option<usize>, palette: &Palette) -> Vec<Row> {
    match view {
        View::Markdown(mode) => markdown(text, mode, active, palette),
        View::Code(language) => code(text, language, active, palette),
    }
}

fn code(text: &str, language: &str, active: Option<usize>, palette: &Palette) -> Vec<Row> {
    let mut syntax = Code::new(language);
    spans(text)
        .into_iter()
        .enumerate()
        .map(|(index, span)| {
            let raw = &text[span];
            // The line being edited still goes through the parser: the lines after it depend on it.
            let markup = syntax.as_mut().and_then(|syntax| syntax.line(&format!("{raw}\n"), palette));
            Row {
                raw: raw.to_owned(),
                markup: markup.filter(|_| active != Some(index)),
                heading: 0,
                code_line: true,
                hidden: false,
            }
        })
        .collect()
}

fn markdown(text: &str, mode: Mode, active: Option<usize>, palette: &Palette) -> Vec<Row> {
    let spans = spans(text);
    // Without a line being edited everything is styled.
    let (mode, selection) = match active.and_then(|index| spans.get(index)) {
        Some(span) if mode == Mode::Live => (Mode::Live, span.clone()),
        _ => (Mode::Read, 0..0),
    };
    let markers = hidden_ranges(text, mode, selection);
    let mut headings = Vec::new();
    let mut code = Vec::new();
    for (event, range) in Parser::new_ext(text, Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => headings.push((range.start, level as i32)),
            Event::Start(Tag::CodeBlock(kind)) => {
                let language = match kind {
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().and_then(languages::token),
                    CodeBlockKind::Indented => None,
                };
                code.push((range, language));
            }
            _ => {}
        }
    }

    let mut rows = Vec::with_capacity(spans.len());
    let mut block = None;
    let mut syntax = None;
    for (index, span) in spans.iter().enumerate() {
        let (start, end) = (span.start, span.end);
        // With its `\n`: the ranges of the parser include it.
        let full_end = (end + 1).min(text.len()).max(end);
        let raw = &text[start..end];
        let hidden = markers.partition_point(|range| range.end <= start);
        let mut displayed = String::new();
        let mut position = start;
        for range in markers[hidden..].iter().take_while(|range| range.start < end) {
            if range.start > position {
                displayed.push_str(&text[position..range.start.min(end)]);
            }
            position = position.max(range.end.min(end));
        }
        if position < end {
            displayed.push_str(&text[position..end]);
        }
        let heading = headings.binary_search_by_key(&start, |(position, _)| *position).map_or(0, |index| headings[index].1);
        let in_block = code.iter().enumerate().take_while(|(_, (range, _))| range.start < full_end).find(|(_, (range, _))| start < range.end);
        let code_line = in_block.is_some();
        let block_index = in_block.map(|(index, _)| index);
        if block != block_index {
            block = block_index;
            syntax = in_block.and_then(|(_, (_, language))| language.and_then(Code::new));
        }
        let editing = active == Some(index);
        let fence = in_block.is_some_and(|(_, (range, _))| {
            let prefix = raw.trim_start();
            (start <= range.start || full_end >= range.end) && (prefix.starts_with("```") || prefix.starts_with("~~~"))
        });
        let highlighted = if code_line && !fence { syntax.as_mut().and_then(|syntax| syntax.line(&format!("{raw}\n"), palette)) } else { None };
        let markup = if editing {
            None
        } else if code_line {
            highlighted
        } else {
            let rich = if heading != 0 || displayed == raw { displayed.as_str() } else { raw };
            Some(rich.to_owned())
        };
        rows.push(Row {
            raw: raw.to_owned(),
            markup,
            heading,
            code_line,
            hidden: !editing && !raw.trim().is_empty() && displayed.trim().is_empty(),
        });
    }
    rows
}

/// What Enter carries to the new line: the indent, and in Markdown the mark of the list («- », «2. », «- [ ] »).
/// `None`: the line is an empty item, and Enter ends the list instead.
pub fn continuation(line: &str, view: View) -> Option<String> {
    let indent: String = line.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
    let rest = &line[indent.len()..];
    match view {
        View::Code(_) => {
            let unit = if indent.starts_with('\t') { "\t" } else { "    " };
            let opens = rest.trim_end().ends_with(['{', '(', '[', ':']);
            Some(if opens { format!("{indent}{unit}") } else { indent })
        }
        View::Markdown(_) => {
            let mark = if let Some(after) = rest.strip_prefix("- [ ] ").or_else(|| rest.strip_prefix("- [x] ")) {
                Some(("- [ ] ".to_string(), after))
            } else if let Some(bullet) = ["- ", "* ", "+ "].iter().find(|bullet| rest.starts_with(**bullet)) {
                Some((bullet.to_string(), &rest[bullet.len()..]))
            } else if let Some(dot) = rest.find(". ").filter(|&dot| dot > 0 && dot <= 9 && rest[..dot].bytes().all(|b| b.is_ascii_digit())) {
                let number: u64 = rest[..dot].parse().unwrap_or(0);
                Some((format!("{}. ", number + 1), &rest[dot + 2..]))
            } else {
                None
            };
            match mark {
                Some((_, after)) if after.trim().is_empty() => None,
                Some((mark, _)) => Some(format!("{indent}{mark}")),
                None => Some(String::new()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_has_a_row_and_fences_hide_away_from_the_cursor() {
        let source = "## Заметка\n\n~~~rs\nfn main() {}\n~~~\n";
        let palette = Palette::from_theme(false);
        let read = rows(source, View::Markdown(Mode::Live), None, &palette);
        assert_eq!(read.len(), spans(source).len());
        assert_eq!(read[0].heading, 2);
        assert!(read[2].hidden && read[4].hidden && !read[3].hidden);
        let active = 3;
        let live = rows(source, View::Markdown(Mode::Live), Some(active), &palette);
        assert_eq!(live[3].raw, "fn main() {}");
        assert!(live.iter().filter(|row| row.code_line).count() >= 3);
    }

    #[test]
    fn enter_continues_lists_and_indents() {
        let markdown = View::Markdown(Mode::Live);
        assert_eq!(continuation("- пункт", markdown).as_deref(), Some("- "));
        assert_eq!(continuation("  9. девятый", markdown).as_deref(), Some("  10. "));
        assert_eq!(continuation("- [x] сделано", markdown).as_deref(), Some("- [ ] "));
        assert_eq!(continuation("- ", markdown), None);
        assert_eq!(continuation("текст", markdown).as_deref(), Some(""));
        assert_eq!(continuation("    if x {", View::Code("rs")).as_deref(), Some("        "));
    }
}

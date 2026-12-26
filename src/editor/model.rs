//! What each line of a Markdown text is (a heading, an item, a row of a table…), which lines make one block, and the
//! inline marks inside a line. Pure functions over the text: the editor lays the lines out from this.

use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Blank,
    /// A line of a paragraph.
    Text,
    /// `#`…`######`; `prefix`: the hashes and the spaces after them.
    Heading { level: u8, prefix: u16 },
    /// A list item: `indent` spaces, then the marker (`-`, `*`, `+`, `1.`, `1)`, with `[ ]` of a task) and its spaces.
    Item { indent: u16, marker: u16, ordered: bool, task: Option<bool>, depth: u8 },
    /// An indented line after an item: more of its text.
    More { indent: u16, depth: u8 },
    /// `>` lines; `prefix`: the `>` signs and spaces.
    Quote { prefix: u16, depth: u8 },
    /// A ``` or ~~~ line that opens or closes a code block.
    Fence,
    /// A line inside a code block.
    Code,
    /// A row of a table; `header`: the first one.
    Row { header: bool },
    /// The `|---|---|` line under the header of a table.
    Rule,
    /// `---`, `***`, `___`.
    Divider,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub kind: Kind,
    /// Which block the line belongs to: the markup of a whole block is shown while the cursor is in it.
    pub block: u32,
}

/// A code block's language (the word after its opening fence), by block.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Outline {
    pub lines: Vec<Line>,
    pub languages: Vec<(u32, String)>,
}

impl Outline {
    pub fn language(&self, block: u32) -> Option<&str> {
        self.languages.iter().find(|(b, _)| *b == block).map(|(_, l)| l.as_str())
    }
}

fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ' || b == b'\t').count()
}

fn fence(line: &str) -> Option<(u8, usize, &str)> {
    let indent = leading_spaces(line);
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let mark = *rest.as_bytes().first()?;
    if mark != b'`' && mark != b'~' {
        return None;
    }
    let count = rest.bytes().take_while(|&b| b == mark).count();
    if count < 3 {
        return None;
    }
    let info = rest[count..].trim();
    if mark == b'`' && info.contains('`') {
        return None;
    }
    Some((mark, count, info))
}

fn heading(line: &str) -> Option<(u8, usize)> {
    let indent = leading_spaces(line);
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let level = rest.bytes().take_while(|&b| b == b'#').count();
    if level == 0 || level > 6 {
        return None;
    }
    // The mark alone is still a text: it becomes a heading with the space after it.
    let after = &rest[level..];
    if !after.starts_with([' ', '\t']) {
        return None;
    }
    let spaces = leading_spaces(after);
    Some((level as u8, indent + level + spaces))
}

fn divider(line: &str) -> bool {
    let trimmed = line.trim();
    if leading_spaces(line) > 3 {
        return false;
    }
    let Some(mark) = trimmed.chars().next().filter(|c| matches!(c, '-' | '*' | '_')) else { return false };
    trimmed.chars().filter(|&c| c == mark).count() >= 3 && trimmed.chars().all(|c| c == mark || c == ' ' || c == '\t')
}

/// `(indent, marker length with its spaces, ordered, task)`.
pub fn item(line: &str) -> Option<(usize, usize, bool, Option<bool>)> {
    let indent = leading_spaces(line);
    let rest = &line[indent..];
    let bytes = rest.as_bytes();
    let (mark_len, ordered) = match bytes.first()? {
        b'-' | b'*' | b'+' => (1, false),
        b'0'..=b'9' => {
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            if digits > 9 || !matches!(bytes.get(digits), Some(b'.' | b')')) {
                return None;
            }
            (digits + 1, true)
        }
        _ => return None,
    };
    let after = &rest[mark_len..];
    if !after.starts_with([' ', '\t']) {
        return None;
    }
    let mut marker = mark_len + leading_spaces(after);
    let content = &rest[marker..];
    let task = if content.len() >= 3 && content.as_bytes()[0] == b'[' && content.as_bytes()[2] == b']' && matches!(content.as_bytes()[1], b' ' | b'x' | b'X')
        && (content.len() == 3 || content[3..].starts_with([' ', '\t']))
    {
        let checked = content.as_bytes()[1] != b' ';
        marker += 3 + leading_spaces(&content[3..]);
        Some(checked)
    } else {
        None
    };
    Some((indent, marker, ordered, task))
}

fn quote(line: &str) -> Option<(usize, u8)> {
    let indent = leading_spaces(line);
    if indent > 3 || !line[indent..].starts_with('>') {
        return None;
    }
    let mut at = indent;
    let mut depth = 0;
    let bytes = line.as_bytes();
    while at < bytes.len() && bytes[at] == b'>' {
        depth += 1;
        at += 1;
        if at < bytes.len() && bytes[at] == b' ' {
            at += 1;
        }
        while at < bytes.len() && bytes[at] == b' ' && bytes.get(at + 1) == Some(&b'>') {
            at += 1;
        }
    }
    Some((at, depth))
}

/// `|---|:---:|` and the like.
fn table_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.contains('-') || (!trimmed.contains('|') && !trimmed.starts_with(':')) {
        return false;
    }
    trimmed.trim_matches('|').split('|').all(|cell| {
        let cell = cell.trim();
        !cell.is_empty() && cell.trim_matches(':').chars().all(|c| c == '-') && cell.contains('-')
    })
}

/// Where the content of every cell of a table row is: trimmed, without the `|` around it.
pub fn cells(line: &str) -> Vec<Range<usize>> {
    let mut cells = Vec::new();
    let bytes = line.as_bytes();
    let mut start = 0;
    let mut code = false;
    let mut at = 0;
    let mut bounds = Vec::new();
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 1,
            b'`' => code = !code,
            b'|' if !code => bounds.push(at),
            _ => {}
        }
        at += 1;
    }
    let mut edges: Vec<usize> = Vec::new();
    edges.extend(bounds.iter().copied());
    let trimmed_start = leading_spaces(line);
    let leading = bounds.first() == Some(&trimmed_start);
    let trailing = bounds.last().is_some_and(|&b| line[b + 1..].trim().is_empty());
    let mut pieces = Vec::new();
    for &edge in &edges {
        pieces.push(start..edge);
        start = edge + 1;
    }
    pieces.push(start..line.len());
    if leading {
        pieces.remove(0);
    }
    if trailing {
        pieces.pop();
    }
    for piece in pieces {
        let text = &line[piece.clone()];
        let lead = text.len() - text.trim_start().len();
        let trail = text.len() - text.trim_end().len();
        let a = piece.start + lead;
        let b = (piece.end - trail).max(a);
        cells.push(a..b);
    }
    cells
}

pub fn outline<'a>(lines: impl IntoIterator<Item = &'a str>) -> Outline {
    let lines: Vec<&str> = lines.into_iter().collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut languages = Vec::new();
    let mut block: u32 = 0;
    let mut open: Option<(u8, usize)> = None;
    let mut table = false;
    let next_block = |out: &Vec<Line>| if out.is_empty() { 0 } else { block_after(out) };
    fn block_after(out: &[Line]) -> u32 {
        out.last().map_or(0, |line| line.block + 1)
    }
    for (index, &text) in lines.iter().enumerate() {
        let previous = out.last().map(|line: &Line| line.kind);
        if let Some((mark, count)) = open {
            let closes = fence(text).is_some_and(|(m, c, info)| m == mark && c >= count && info.is_empty());
            out.push(Line { kind: if closes { Kind::Fence } else { Kind::Code }, block });
            if closes {
                open = None;
            }
            continue;
        }
        if let Some((mark, count, info)) = fence(text) {
            block = next_block(&out);
            open = Some((mark, count));
            let word = info.split_whitespace().next().unwrap_or_default();
            if !word.is_empty() {
                languages.push((block, word.to_owned()));
            }
            out.push(Line { kind: Kind::Fence, block });
            table = false;
            continue;
        }
        if text.trim().is_empty() {
            block = next_block(&out);
            out.push(Line { kind: Kind::Blank, block });
            table = false;
            continue;
        }
        if table && text.contains('|') {
            out.push(Line { kind: Kind::Row { header: false }, block });
            continue;
        }
        table = false;
        if text.contains('|') && lines.get(index + 1).is_some_and(|next| table_rule(next)) && !cells(text).is_empty() {
            block = next_block(&out);
            out.push(Line { kind: Kind::Row { header: true }, block });
            continue;
        }
        if previous == Some(Kind::Row { header: true }) && table_rule(text) {
            out.push(Line { kind: Kind::Rule, block });
            table = true;
            continue;
        }
        if let Some((level, prefix)) = heading(text) {
            block = next_block(&out);
            out.push(Line { kind: Kind::Heading { level, prefix: prefix as u16 }, block });
            continue;
        }
        if divider(text) {
            block = next_block(&out);
            out.push(Line { kind: Kind::Divider, block });
            continue;
        }
        if let Some((indent, marker, ordered, task)) = item(text) {
            block = next_block(&out);
            let depth = (indent / 2).min(8) as u8;
            out.push(Line { kind: Kind::Item { indent: indent as u16, marker: marker as u16, ordered, task, depth }, block });
            continue;
        }
        let quoted = matches!(previous, Some(Kind::Quote { .. }));
        // `>` alone starts nothing yet; inside a quote it is an empty line of it.
        if let Some((prefix, depth)) = quote(text).filter(|_| quoted || text.trim() != ">" || text.ends_with(' ')) {
            if !quoted {
                block = next_block(&out);
            }
            out.push(Line { kind: Kind::Quote { prefix: prefix as u16, depth }, block });
            continue;
        }
        let indent = leading_spaces(text);
        match previous {
            Some(Kind::Item { depth, .. } | Kind::More { depth, .. }) if indent >= 2 => {
                out.push(Line { kind: Kind::More { indent: indent as u16, depth }, block });
            }
            Some(Kind::Text) => out.push(Line { kind: Kind::Text, block }),
            _ => {
                block = next_block(&out);
                out.push(Line { kind: Kind::Text, block });
            }
        }
    }
    Outline { lines: out, languages }
}

/// Where the text of a line starts after its block markup (`## `, `- [ ] `, `> `, the indent of more item text).
pub fn content_start(kind: Kind) -> usize {
    match kind {
        Kind::Heading { prefix, .. } => prefix as usize,
        Kind::Item { indent, marker, .. } => (indent + marker) as usize,
        Kind::More { indent, .. } => indent as usize,
        Kind::Quote { prefix, .. } => prefix as usize,
        _ => 0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Strong,
    Emphasis,
    Strike,
    Code,
    Link,
}

/// A styled piece of a line and the markup around it (`**`, `` ` ``, `[`, `](url)`), all in line bytes. An address
/// written as it is is a link without markup.
#[derive(Clone, Debug, PartialEq)]
pub struct Inline {
    pub mark: Mark,
    pub range: Range<usize>,
    pub markup: Vec<Range<usize>>,
}

fn is_space(c: Option<char>) -> bool {
    c.is_none_or(char::is_whitespace)
}

fn is_word(c: Option<char>) -> bool {
    c.is_some_and(char::is_alphanumeric)
}

/// How far to go over a backslash: with the sign it escapes, or alone when it is just a character (`C:\Папка`: the
/// letter after it may be several bytes long).
fn escaped(bytes: &[u8], at: usize) -> usize {
    if bytes.get(at + 1).is_some_and(u8::is_ascii_punctuation) { 2 } else { 1 }
}

/// The inline marks of `text` from byte `from` on: code spans, links, strong, emphasis, strikethrough.
pub fn inline(text: &str, from: usize) -> Vec<Inline> {
    let mut marks = Vec::new();
    let bytes = text.as_bytes();
    // Code spans first: nothing inside them is markup.
    let mut busy: Vec<Range<usize>> = Vec::new();
    let mut at = from;
    while at < bytes.len() {
        if bytes[at] == b'\\' {
            at += escaped(bytes, at);
            continue;
        }
        if bytes[at] == b'`' {
            let run = bytes[at..].iter().take_while(|&&b| b == b'`').count();
            let mut look = at + run;
            let mut closed = None;
            while look < bytes.len() {
                if bytes[look] == b'`' {
                    let other = bytes[look..].iter().take_while(|&&b| b == b'`').count();
                    if other == run {
                        closed = Some(look);
                        break;
                    }
                    look += other;
                } else {
                    look += 1;
                }
            }
            if let Some(close) = closed {
                marks.push(Inline { mark: Mark::Code, range: at + run..close, markup: vec![at..at + run, close..close + run] });
                busy.push(at..close + run);
                at = close + run;
                continue;
            }
            at += run;
            continue;
        }
        at += 1;
    }
    let free = |range: &Range<usize>, busy: &[Range<usize>]| busy.iter().all(|b| range.end <= b.start || range.start >= b.end);
    // Links and pictures: [text](url), ![alt](url).
    let mut at = from;
    while let Some(offset) = text[at..].find('[') {
        let open = at + offset;
        at = open + 1;
        if open > 0 && bytes[open - 1] == b'\\' || !free(&(open..open + 1), &busy) {
            continue;
        }
        let image = open > from && bytes[open - 1] == b'!';
        let Some(close) = text[open + 1..].find("](").map(|i| open + 1 + i) else { continue };
        let Some(end) = text[close + 2..].find(')').map(|i| close + 2 + i) else { continue };
        if text[open + 1..close].contains('[') {
            continue;
        }
        let start = if image { open - 1 } else { open };
        if !free(&(start..end + 1), &busy) {
            continue;
        }
        marks.push(Inline { mark: Mark::Link, range: open + 1..close, markup: vec![start..open + 1, close..end + 1] });
        busy.push(close..end + 1);
        busy.push(start..open + 1);
        at = end + 1;
    }
    for range in addresses(text, from) {
        // The name of a link that is an address itself is that link already.
        let named = marks.iter().any(|mark| mark.mark == Mark::Link && mark.range.start < range.end && range.start < mark.range.end);
        if !named && free(&range, &busy) {
            busy.push(range.clone());
            marks.push(Inline { mark: Mark::Link, range, markup: Vec::new() });
        }
    }
    // Strong, emphasis, strikethrough: delimiters paired on the line.
    let mut openers: Vec<(&'static str, usize)> = Vec::new();
    let mut at = from;
    while at < bytes.len() {
        let byte = bytes[at];
        if byte == b'\\' {
            at += escaped(bytes, at);
            continue;
        }
        if !matches!(byte, b'*' | b'_' | b'~') || !free(&(at..at + 1), &busy) {
            at += text[at..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        let run = bytes[at..].iter().take_while(|&&b| b == byte).count();
        let before = text[..at].chars().next_back();
        let after = text[at + run..].chars().next();
        let mut can_open = !is_space(after);
        let mut can_close = !is_space(before);
        if byte == b'_' {
            can_open &= !is_word(before);
            can_close &= !is_word(after);
        }
        let mut left = run;
        let mut position = at;
        let (double, single): (&'static str, Option<&'static str>) = match byte {
            b'*' => ("**", Some("*")),
            b'_' => ("__", Some("_")),
            _ => ("~~", None),
        };
        let kind = |delimiter: &str| match delimiter {
            "**" | "__" => Mark::Strong,
            "~~" => Mark::Strike,
            _ => Mark::Emphasis,
        };
        while left > 0 {
            if single.is_none() && left < 2 {
                break;
            }
            let found = if can_close { openers.iter().rposition(|(d, _)| d.as_bytes()[0] == byte) } else { None };
            if let Some(index) = found {
                let (delimiter, open) = openers[index];
                let width = delimiter.len();
                openers.truncate(index);
                if left >= width {
                    if open + width < position {
                        marks.push(Inline { mark: kind(delimiter), range: open + width..position, markup: vec![open..open + width, position..position + width] });
                    }
                    left -= width;
                    position += width;
                } else {
                    // One mark left against two: the inner one of the two closes, the outer stays open.
                    let inner = open + 1;
                    if inner + 1 < position {
                        marks.push(Inline { mark: Mark::Emphasis, range: inner + 1..position, markup: vec![inner..inner + 1, position..position + 1] });
                    }
                    if let Some(single) = single {
                        openers.push((single, open));
                    }
                    left -= 1;
                    position += 1;
                }
            } else if can_open {
                let delimiter = if left >= 2 { double } else { single.unwrap_or(double) };
                openers.push((delimiter, position));
                left -= delimiter.len();
                position += delimiter.len();
            } else {
                break;
            }
        }
        at += run;
    }
    marks.sort_by_key(|m| (m.range.start, m.range.end));
    marks
}

/// The link of a line that byte `at` is in (its text or its markup): the bytes of its text and the address.
pub fn link(text: &str, at: usize) -> Option<(Range<usize>, String)> {
    let (whole, address) = inline(text, 0).into_iter().find_map(|mark| match &mark.markup[..] {
        [open, close] if mark.mark == Mark::Link && (open.start..=close.end).contains(&at) => Some((open.start..close.end, close.clone())),
        _ => None,
    })?;
    let address = text[address].strip_prefix("](")?.strip_suffix(')')?.trim();
    // `<a b>` may have spaces in it, anything else ends at the first one: a title follows.
    let address = match address.strip_prefix('<').and_then(|rest| rest.split_once('>')) {
        Some((address, _)) => address,
        None => address.split_whitespace().next()?,
    };
    Some((whole, address.to_owned()))
}

/// The addresses written as they are (`https://…`), from byte `from` on.
fn addresses(text: &str, mut from: usize) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    while let Some(at) = text[from..].find("http") {
        let start = from + at;
        let rest = &text[start..];
        from = start + 4;
        let Some(name) = rest.strip_prefix("https://").or_else(|| rest.strip_prefix("http://")) else { continue };
        if !name.starts_with(char::is_alphanumeric) {
            continue;
        }
        let end = rest.find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`' | '|')).unwrap_or(rest.len());
        // The sentence goes on after the address.
        let mut address = rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '*', '_', '»']);
        while address.ends_with(')') && address.matches(')').count() > address.matches('(').count() {
            address = &address[..address.len() - 1];
        }
        found.push(start..start + address.len());
        from = start + end;
    }
    found
}

/// The one of them that byte `at` is in.
pub fn address(text: &str, at: usize) -> Option<(Range<usize>, String)> {
    addresses(text, 0).into_iter().find(|range| (range.start..=range.end).contains(&at)).map(|range| (range.clone(), text[range].to_owned()))
}

/// A heading of the text, for the outline beside it.
#[derive(Clone, Debug, PartialEq)]
pub struct Heading {
    pub line: usize,
    pub level: u8,
    pub title: String,
}

pub fn headings<'a>(outline: &Outline, lines: impl IntoIterator<Item = &'a str>) -> Vec<Heading> {
    lines
        .into_iter()
        .zip(&outline.lines)
        .enumerate()
        .filter_map(|(index, (text, line))| match line.kind {
            Kind::Heading { level, prefix } => {
                let rest = text.get(prefix as usize..).unwrap_or_default().trim_end_matches(['#', ' ']).trim();
                let mut title = String::new();
                let mut copied = 0;
                for mark in inline(rest, 0) {
                    for markup in &mark.markup {
                        if markup.start >= copied {
                            title.push_str(&rest[copied..markup.start]);
                        }
                        copied = copied.max(markup.end);
                    }
                }
                title.push_str(&rest[copied.min(rest.len())..]);
                (!title.trim().is_empty()).then(|| Heading { line: index, level, title: title.trim().to_owned() })
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<Kind> {
        outline(text.split('\n')).lines.into_iter().map(|line| line.kind).collect()
    }

    #[test]
    fn lines_get_their_kinds_and_blocks() {
        let text = "# Заголовок\nпервая\nвторая\n\n- пункт\n  ещё текст\n- [x] задача\n> цитата\n```rs\nfn main() {}\n```\n| a | b |\n|---|---|\n| 1 | 2 |\n---";
        let outline = outline(text.split('\n'));
        let found: Vec<Kind> = outline.lines.iter().map(|l| l.kind).collect();
        assert_eq!(found[0], Kind::Heading { level: 1, prefix: 2 });
        assert_eq!(found[1], Kind::Text);
        assert_eq!(outline.lines[1].block, outline.lines[2].block);
        assert_eq!(found[3], Kind::Blank);
        assert!(matches!(found[4], Kind::Item { marker: 2, ordered: false, task: None, .. }));
        assert!(matches!(found[5], Kind::More { indent: 2, .. }));
        assert_eq!(outline.lines[4].block, outline.lines[5].block);
        assert!(matches!(found[6], Kind::Item { marker: 6, task: Some(true), .. }));
        assert_ne!(outline.lines[5].block, outline.lines[6].block);
        assert!(matches!(found[7], Kind::Quote { prefix: 2, depth: 1 }));
        assert_eq!(&found[8..11], &[Kind::Fence, Kind::Code, Kind::Fence]);
        assert_eq!(outline.language(outline.lines[9].block), Some("rs"));
        assert_eq!(&found[11..14], &[Kind::Row { header: true }, Kind::Rule, Kind::Row { header: false }]);
        assert_eq!(outline.lines[11].block, outline.lines[13].block);
        assert_eq!(found[14], Kind::Divider);
        assert_eq!(kinds("1. one\n2) two")[1], Kind::Item { indent: 0, marker: 3, ordered: true, task: None, depth: 0 });
        assert_eq!(kinds("#hashtag")[0], Kind::Text);
    }

    #[test]
    fn a_mark_alone_is_still_text() {
        for alone in ["-", "#", "##", "1.", ">", "+"] {
            assert_eq!(kinds(alone)[0], Kind::Text, "{alone}");
        }
        assert!(matches!(kinds("- ")[0], Kind::Item { marker: 2, .. }));
        assert!(matches!(kinds("> a\n>\n> b")[1], Kind::Quote { prefix: 1, .. }));
    }

    #[test]
    fn addresses_of_links() {
        let line = "см. [тут](Vision.md \"имя\") и (https://a.b/c_(d)), <http://x.y>.";
        let of = |piece: &str| line.find(piece).unwrap();
        assert_eq!(link(line, of("тут")).unwrap().1, "Vision.md");
        assert_eq!(link(line, of("см")), None);
        assert_eq!(address(line, of("a.b")).unwrap().1, "https://a.b/c_(d)");
        assert_eq!(address(line, of("x.y")).unwrap().1, "http://x.y");
        assert_eq!(address("(https://a.b)", 5).unwrap().1, "https://a.b");
        assert_eq!(address("http", 1), None);
        assert_eq!(link("[a](<b c>)", 1).unwrap().1, "b c");
    }

    #[test]
    fn inline_marks_pair_up() {
        let line = "a **bold** and *it* `co*de` [link](http://x) ~~gone~~ snake_case_name";
        let marks = inline(line, 0);
        let text = |m: &Inline| &line[m.range.clone()];
        assert!(marks.iter().any(|m| m.mark == Mark::Strong && text(m) == "bold"));
        assert!(marks.iter().any(|m| m.mark == Mark::Emphasis && text(m) == "it"));
        assert!(marks.iter().any(|m| m.mark == Mark::Code && text(m) == "co*de"));
        let link = marks.iter().find(|m| m.mark == Mark::Link).unwrap();
        assert_eq!(text(link), "link");
        assert_eq!(&line[link.markup[1].clone()], "](http://x)");
        assert!(marks.iter().any(|m| m.mark == Mark::Strike && text(m) == "gone"));
        assert!(!marks.iter().any(|m| m.mark == Mark::Emphasis && text(m).contains("case")));
        let nested = inline("***both***", 0);
        assert_eq!(nested.len(), 2);
        let line = "**https://a.b/x_y_z** `https://c.d` [https://e.f](https://e.f) http://я.рф.";
        let links: Vec<&str> = inline(line, 0).iter().filter(|m| m.mark == Mark::Link).map(|m| &line[m.range.clone()]).collect();
        assert_eq!(links, ["https://a.b/x_y_z", "https://e.f", "http://я.рф"]);
        assert!(!inline(line, 0).iter().any(|m| m.mark == Mark::Emphasis));
    }

    #[test]
    fn table_cells_and_headings() {
        let row = "| имя | `a|b` | x |";
        let pieces: Vec<&str> = cells(row).into_iter().map(|r| &row[r]).collect();
        assert_eq!(pieces, ["имя", "`a|b`", "x"]);
        let bare = "a | b";
        assert_eq!(cells(bare).len(), 2);
        let text = "# Один **два**\nтекст\n## Три ##";
        let outline = outline(text.split('\n'));
        let found = headings(&outline, text.split('\n'));
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].title, "Один два");
        assert_eq!(found[1].title, "Три");
        assert_eq!(found[1].level, 2);
    }
}

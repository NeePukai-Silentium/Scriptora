//! Carrying a block of a text to another place: which lines make it, where it can go, and what the text is then. Pure
//! functions over the lines: the editor shows the block and the place and puts the new text in.
//! - A block is a heading, a paragraph, a quote, a table, a block of code, or an item of a list with what is nested in it.
//! - It goes only between other blocks. An item comes to the list it is put in: with its indent and its kind of mark.
//! - Blocks stay apart by an empty line, and none is left where the block was. The numbers of the lists follow.

use std::borrow::Cow;
use std::ops::Range;

use super::model::{self, Kind, Line};

/// Between which lines a block goes, with the empty lines there, and the indent an item gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub from: usize,
    pub to: usize,
    pub indent: usize,
}

/// The paragraphs of a plain text, as Markdown would have them.
pub fn paragraphs<'a>(texts: impl IntoIterator<Item = &'a str>) -> Vec<Line> {
    let mut block = 0;
    let mut last = Kind::Blank;
    texts
        .into_iter()
        .map(|text| {
            let kind = if text.trim().is_empty() { Kind::Blank } else { Kind::Text };
            block += (kind == Kind::Blank || last == Kind::Blank) as u32;
            last = kind;
            Line { kind, block }
        })
        .collect()
}

fn indent_of(kind: Kind) -> Option<usize> {
    match kind {
        Kind::Item { indent, .. } => Some(indent as usize),
        _ => None,
    }
}

/// The line of the item that line `at` belongs to.
fn owner(lines: &[Line], at: usize) -> Option<usize> {
    let head = (0..=at).rev().find(|&i| !matches!(lines[i].kind, Kind::More { .. }))?;
    indent_of(lines[head].kind).map(|_| head)
}

/// The lines that are never torn apart: a whole block, or an item without what is nested in it.
pub fn unit(lines: &[Line], at: usize) -> Range<usize> {
    if let Some(head) = owner(lines, at) {
        let more = lines[head + 1..].iter().take_while(|line| matches!(line.kind, Kind::More { .. })).count();
        return head..head + 1 + more;
    }
    let same = |line: &&Line| line.block == lines[at].block;
    at - lines[..at].iter().rev().take_while(same).count()..at + lines[at..].iter().take_while(same).count()
}

fn blanks_before(lines: &[Line], at: usize) -> usize {
    lines[..at].iter().rev().take_while(|line| line.kind == Kind::Blank).count()
}

fn blanks_after(lines: &[Line], at: usize) -> usize {
    lines[at..].iter().take_while(|line| line.kind == Kind::Blank).count()
}

/// The block line `at` is in; an empty line is in none.
pub fn block(lines: &[Line], at: usize) -> Option<Range<usize>> {
    if lines.get(at)?.kind == Kind::Blank {
        return None;
    }
    let mut found = unit(lines, at);
    if let Some(indent) = indent_of(lines[found.start].kind) {
        // What is nested, over empty lines too.
        loop {
            let next = found.end + blanks_after(lines, found.end);
            match lines.get(next).and_then(|line| indent_of(line.kind)) {
                Some(deeper) if deeper > indent => found.end = unit(lines, next).end,
                _ => break,
            }
        }
    }
    Some(found)
}

/// Where the block `taken` goes when the mouse is over line `at`: before what is there, or after it (`lower`). `None`:
/// it is there already.
pub fn place(lines: &[Line], taken: &Range<usize>, at: usize, lower: bool) -> Option<Place> {
    let over = (lines[at].kind != Kind::Blank).then(|| unit(lines, at));
    let edge = over.as_ref().map_or(at, |unit| if lower { unit.end } else { unit.start });
    let (from, to) = (edge - blanks_before(lines, edge), edge + blanks_after(lines, edge));
    if to >= taken.start && from <= taken.end {
        return None;
    }
    let mut indent = 0;
    if indent_of(lines[taken.start].kind).is_some() {
        let before = from.checked_sub(1).and_then(|last| owner(lines, last)).and_then(|head| indent_of(lines[head].kind));
        let after = lines.get(to).and_then(|line| indent_of(line.kind));
        indent = match (before, after) {
            // Under an item with others nested in it: the first of them.
            (Some(before), Some(after)) if after > before => after,
            (Some(_), Some(after)) if over.is_some() && !lower => after,
            (Some(before), _) => before,
            (None, after) => after.unwrap_or(0),
        };
    }
    Some(Place { from, to, indent })
}

/// The items of the list the item `at` is in: beside it, as deep, numbered or not as it is.
fn list(lines: &[Line], at: usize) -> Vec<usize> {
    let Kind::Item { indent, ordered, .. } = lines[at].kind else { return Vec::new() };
    // `None`: the list is over; `Some(false)`: something of its items.
    let beside = |kind: Kind| match kind {
        Kind::Item { indent: other, ordered: numbered, .. } if other == indent => (numbered == ordered).then_some(true),
        Kind::Item { indent: other, .. } => (other > indent).then_some(false),
        Kind::More { .. } | Kind::Blank => Some(false),
        _ => None,
    };
    let walk = |line: usize| beside(lines[line].kind).map(|found| (line, found));
    let mut items: Vec<usize> = (0..at).rev().map_while(walk).filter(|step| step.1).map(|step| step.0).collect();
    items.reverse();
    items.extend((at..lines.len()).map_while(walk).filter(|step| step.1).map(|step| step.0));
    items
}

/// The sign of an item: `-`, `12.`, without the spaces after it.
fn sign(text: &str) -> Range<usize> {
    let start = text.len() - text.trim_start().len();
    start..start + text[start..].find([' ', '\t']).unwrap_or(text.len() - start)
}

fn number(text: &str) -> u64 {
    text[sign(text)].trim_end_matches(['.', ')']).parse().unwrap_or(1)
}

/// The text with the block `taken` at `place`, and the line it starts at there.
pub fn carry<'a>(lines: &[Line], texts: &[&'a str], taken: Range<usize>, place: Place) -> (Vec<Cow<'a, str>>, usize) {
    let item = |at: usize| matches!(lines[at].kind, Kind::Item { .. } | Kind::More { .. });
    let own = indent_of(lines[taken.start].kind);
    // Every new line with the old one it is.
    let mut fresh: Vec<(Cow<str>, Option<usize>)> = Vec::with_capacity(texts.len() + 2);
    let kept = |range: Range<usize>| range.map(|line| (Cow::Borrowed(texts[line]), Some(line)));
    let empty = |count: usize| std::iter::repeat_n((Cow::Borrowed(""), None), count);

    // The hole: the two blocks around it stay apart as they were from the one taken.
    let (above, below) = (blanks_before(lines, taken.start), blanks_after(lines, taken.end));
    let (left, right) = (taken.start - above, taken.end + below);
    let hole = match (left > 0, right < lines.len()) {
        (false, _) => above,
        (_, false) => below,
        _ => {
            let alone = |at: usize| matches!(lines[at].kind, Kind::Heading { .. } | Kind::Item { .. } | Kind::More { .. } | Kind::Fence);
            above.max(below).max(!(alone(left - 1) || alone(right)) as usize)
        }
    };

    // The new place: a list takes an item in as close as its own ones are, everything else is apart.
    let blanks = place.to - place.from;
    let (prev, next) = (place.from.checked_sub(1), (place.to < lines.len()).then_some(place.to));
    let (list_above, list_below) = (own.is_some() && prev.is_some_and(item), own.is_some() && next.is_some_and(item));
    let spaced = || {
        let head = prev.and_then(|line| owner(lines, line)).unwrap_or(0);
        let gap = blanks_before(lines, head);
        if gap > 0 && head > gap && item(head - gap - 1) { gap } else { 0 }
    };
    let lead = match (prev, list_above) {
        (None, _) => blanks,
        (_, true) if list_below => blanks,
        (_, true) => spaced(),
        _ if list_below => blanks,
        _ => 1,
    };
    let trail = match (next, list_below) {
        (None, _) => blanks,
        (_, true) if list_above => blanks,
        (_, true) => spaced_below(lines, place.to),
        _ => blanks.max(1),
    };

    let mut block: Vec<(Cow<str>, Option<usize>)> = kept(taken.clone()).collect();
    if let Some(own) = own {
        for (text, _) in &mut block {
            if text.trim().is_empty() {
                continue;
            }
            if place.indent > own {
                *text = format!("{}{text}", " ".repeat(place.indent - own)).into();
            } else {
                let spaces = text.len() - text.trim_start().len();
                *text = text[spaces.min(own - place.indent)..].to_owned().into();
            }
        }
        // The mark of the list it comes to.
        let deep = |at: usize| indent_of(lines[at].kind);
        let neighbour = (0..place.from)
            .rev()
            .take_while(|&at| item(at) && deep(at).is_none_or(|indent| indent >= place.indent) || lines[at].kind == Kind::Blank)
            .find(|&at| deep(at) == Some(place.indent))
            .or(next.filter(|&at| deep(at) == Some(place.indent)));
        if let Some(neighbour) = neighbour {
            let theirs = &texts[neighbour][sign(texts[neighbour])];
            let (text, _) = &mut block[0];
            let mine = sign(text);
            let numbered = |sign: &str| sign.starts_with(|c: char| c.is_ascii_digit());
            let end = |sign: &str| sign.chars().next_back();
            if numbered(theirs) != numbered(&text[mine.clone()]) || end(theirs) != end(&text[mine.clone()]) {
                let mut changed = text.to_string();
                changed.replace_range(mine, theirs);
                *text = changed.into();
            }
        }
    }

    let at;
    if place.to <= left {
        fresh.extend(kept(0..place.from));
        fresh.extend(empty(lead));
        at = fresh.len();
        fresh.append(&mut block);
        fresh.extend(empty(trail));
        fresh.extend(kept(place.to..left));
        fresh.extend(empty(hole));
        fresh.extend(kept(right..lines.len()));
    } else {
        fresh.extend(kept(0..left));
        fresh.extend(empty(hole));
        fresh.extend(kept(right..place.from));
        fresh.extend(empty(lead));
        at = fresh.len();
        fresh.append(&mut block);
        fresh.extend(empty(trail));
        fresh.extend(kept(place.to..lines.len()));
    }
    if own.is_some() {
        renumber(lines, texts, taken.start, &mut fresh, at);
    }
    (fresh.into_iter().map(|line| line.0).collect(), at)
}

/// How far apart the items under `at` are.
fn spaced_below(lines: &[Line], at: usize) -> usize {
    let end = block(lines, at).map_or(at, |block| block.end);
    let gap = blanks_after(lines, end);
    let goes_on = lines.get(end + gap).is_some_and(|line| indent_of(line.kind).is_some() && indent_of(line.kind) == indent_of(lines[at].kind));
    if goes_on { gap } else { 0 }
}

/// The numbers of the list an item came to and of the one it left: from the number the list started with.
fn renumber(lines: &[Line], texts: &[&str], taken: usize, fresh: &mut [(Cow<str>, Option<usize>)], at: usize) {
    let outline = model::outline(fresh.iter().map(|line| line.0.as_ref())).lines;
    let left = list(lines, taken).into_iter().find(|&item| item != taken);
    let left = left.and_then(|item| fresh.iter().position(|line| line.1 == Some(item)));
    for start in [Some(at), left].into_iter().flatten() {
        if !matches!(outline[start].kind, Kind::Item { ordered: true, .. }) {
            continue;
        }
        let items = list(&outline, start);
        // As the list was before, the item that came to it left out.
        let before = items.iter().filter(|&&item| item != at).find_map(|&item| fresh[item].1);
        let numbers: Vec<u64> = before.map(|item| list(lines, item).iter().map(|&item| number(texts[item])).collect()).unwrap_or_default();
        let first = numbers.first().copied().unwrap_or(1);
        // «1. 1. 1.» is a way to number, too.
        let step = (numbers.len() < 2 || numbers[0] != numbers[1]) as u64;
        for (index, &item) in items.iter().enumerate() {
            let text = &mut fresh[item].0;
            let sign = sign(text);
            let digits = sign.start..sign.end - 1;
            let wanted = (first + index as u64 * step).to_string();
            if text[digits.clone()] != wanted {
                let mut changed = text.to_string();
                changed.replace_range(digits, &wanted);
                *text = changed.into();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Takes the block at line `from` and lets it go over line `to`, its lower half or the upper one.
    fn dropped(text: &str, from: usize, to: usize, lower: bool) -> String {
        let texts: Vec<&str> = text.split('\n').collect();
        let lines = model::outline(texts.iter().copied()).lines;
        let taken = block(&lines, from).unwrap();
        let Some(place) = place(&lines, &taken, to, lower) else { return text.into() };
        let (fresh, at) = carry(&lines, &texts, taken.clone(), place);
        let words = |line: &str| line.trim_start_matches(|c: char| !c.is_alphabetic()).to_owned();
        assert_eq!(words(&fresh[at]), words(texts[taken.start]), "{fresh:?}");
        fresh.join("\n")
    }

    #[test]
    fn a_block_is_whole() {
        let text = "# Заголовок\nпервая\nвторая\n\n- a\n  ещё\n  - b\n\n  - c\n- d\n```\nкод\n\nещё\n```\n| a | b |\n|---|---|\n| 1 | 2 |";
        let texts: Vec<&str> = text.split('\n').collect();
        let lines = model::outline(texts).lines;
        let found = |at| block(&lines, at);
        assert_eq!(found(0), Some(0..1));
        assert_eq!(found(2), Some(1..3));
        assert_eq!(found(3), None);
        assert_eq!(found(5), Some(4..9));
        assert_eq!(found(6), Some(6..7));
        assert_eq!(found(9), Some(9..10));
        assert_eq!(found(12), Some(10..15));
        assert_eq!(found(16), Some(15..18));
        let plain = paragraphs("a\nb\n\nc".split('\n'));
        assert_eq!((block(&plain, 1), block(&plain, 2), block(&plain, 3)), (Some(0..2), None, Some(3..4)));
    }

    #[test]
    fn paragraphs_stay_apart() {
        assert_eq!(dropped("a\n\nb\n\nc", 0, 4, true), "b\n\nc\n\na");
        assert_eq!(dropped("a\n\nb\n\nc\n", 4, 0, false), "c\n\na\n\nb\n");
        assert_eq!(dropped("# a\nb\n\nc", 1, 3, true), "# a\n\nc\n\nb");
        // Without the heading between them the two would become one.
        assert_eq!(dropped("a\n# b\nc\n\nd", 1, 4, false), "a\n\nc\n\n# b\n\nd");
        // Over the empty line beside it a block stays.
        assert_eq!(dropped("a\n\nb", 0, 1, true), "a\n\nb");
        assert_eq!(dropped("a\n\nb", 0, 2, false), "a\n\nb");
        // Two empty lines before a heading are left to it.
        assert_eq!(dropped("a\n\n\n# b\n\nc", 5, 0, true), "a\n\nc\n\n\n# b");
        assert_eq!(dropped("```\n# a\n```\nb", 1, 3, true), "b\n\n```\n# a\n```");
    }

    #[test]
    fn items_come_to_the_list() {
        assert_eq!(dropped("- a\n- b\n- c", 0, 2, true), "- b\n- c\n- a");
        assert_eq!(dropped("- a\n  - x\n- b", 0, 2, true), "- b\n- a\n  - x");
        // Under an item with nested ones: the first of them; among them: as deep as they are.
        assert_eq!(dropped("- a\n  - x\n- b\n  - y", 2, 0, true), "- a\n  - b\n    - y\n  - x");
        assert_eq!(dropped("- a\n  - x\n- b", 1, 2, true), "- a\n- b\n- x");
        assert_eq!(dropped("- a\n  - x\n- b\n- c", 3, 1, true), "- a\n  - x\n  - c\n- b");
        assert_eq!(dropped("- a\n  - x\n- b\n- c", 3, 2, false), "- a\n  - x\n- c\n- b");
        // A list with empty lines between its items has them after, too.
        assert_eq!(dropped("- a\n\n- b\n\n- c", 4, 0, true), "- a\n\n- c\n\n- b");
        assert_eq!(dropped("- a\n\n- b\n\n- c", 0, 4, true), "- b\n\n- c\n\n- a");
        // Out of a list and into it from a text.
        assert_eq!(dropped("- a\n- b\n\nтекст\n\nконец", 1, 3, true), "- a\n\nтекст\n\n- b\n\nконец");
        assert_eq!(dropped("текст\n\n- a\n- b", 0, 2, true), "- a\n\nтекст\n\n- b");
    }

    #[test]
    fn numbers_follow() {
        assert_eq!(dropped("1. a\n2. b\n3. c", 0, 2, true), "1. b\n2. c\n3. a");
        assert_eq!(dropped("1. a\n2. b\n3. c", 2, 0, false), "1. c\n2. a\n3. b");
        assert_eq!(dropped("5) a\n6) b\n7) c", 1, 2, true), "5) a\n6) c\n7) b");
        assert_eq!(dropped("1. a\n1. b\n1. c", 0, 2, true), "1. b\n1. c\n1. a");
        // From one list to another: both are counted again, a bullet becomes a number.
        assert_eq!(dropped("1. a\n2. b\n3. c\n\nтекст\n\n- x\n- y", 0, 7, false), "1. b\n2. c\n\nтекст\n\n- x\n- a\n- y");
        assert_eq!(dropped("4. a\n5. b\n\nтекст\n\n- [x] c\n- d", 5, 1, false), "4. a\n5. [x] c\n6. b\n\nтекст\n\n- d");
        assert_eq!(dropped("текст\n\n3. a\n4. b", 3, 0, false), "1. b\n\nтекст\n\n3. a");
        let long: Vec<String> = (1..=10).map(|n| format!("{n}. п{n}")).collect();
        let moved = dropped(&long.join("\n"), 9, 0, false);
        assert!(moved.starts_with("1. п10\n2. п1\n") && moved.ends_with("\n10. п9"), "{moved}");
    }

    /// Whatever is taken wherever, no line of the text is lost, and the block is a block there.
    #[test]
    fn nothing_is_lost() {
        let text = "# H\nтекст\nещё\n\n1. a\n   more\n   - x\n\n   - y\n2. b\n\n\n> q\n> r\n---\n```rs\nfn a() {}\n\n```\n| a | b |\n|---|---|\n| 1 | 2 |\n- z\n\t- t\nхвост\n";
        let texts: Vec<&str> = text.split('\n').collect();
        let lines = model::outline(texts.iter().copied()).lines;
        let words = |texts: &[&str]| {
            let mut words: Vec<String> = texts.iter().map(|line| line.trim_start_matches([' ', '\t', '-', '1', '2', '3', '4', '.', ')']).to_owned()).filter(|line| !line.is_empty()).collect();
            words.sort();
            words
        };
        for from in 0..lines.len() {
            let Some(taken) = block(&lines, from) else { continue };
            for to in 0..lines.len() {
                for lower in [false, true] {
                    let Some(place) = place(&lines, &taken, to, lower) else { continue };
                    let (fresh, at) = carry(&lines, &texts, taken.clone(), place);
                    let fresh: Vec<&str> = fresh.iter().map(Cow::as_ref).collect();
                    assert_eq!(words(&fresh), words(&texts), "{from} → {to} {lower}");
                    let there = block(&model::outline(fresh.iter().copied()).lines, at).unwrap();
                    assert!(there.start == at && there.len() >= taken.len(), "{from} → {to} {lower}: {fresh:#?}");
                }
            }
        }
    }
}

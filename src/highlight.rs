use std::ops::Range;
use std::sync::LazyLock;

use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxSet};

pub type Color = [u8; 4];

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// Colors of code from the theme (`syntax_*` of styles.ini), light or dark.
pub struct Palette {
    rules: Vec<(Scope, Color)>,
    normal: Color,
}

fn hex(value: &str) -> Option<Color> {
    if value.len() != 6 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |at: usize| u8::from_str_radix(&value[at..at + 2], 16).ok();
    Some([channel(0)?, channel(2)?, channel(4)?, 255])
}

impl Palette {
    pub fn from_theme(dark: bool) -> Self {
        let theme = if dark { "dark." } else { "light." };
        let values = crate::silentium::config::values(crate::silentium::styles::BUILT_IN);
        let color = |key: &str| values.iter().find_map(|(name, value)| (name.strip_prefix(theme) == Some(key)).then(|| hex(value)).flatten());
        let rules = [
            ("keyword.operator", "syntax_operator"),
            ("keyword", "syntax_keyword"),
            ("storage.type", "syntax_type"),
            ("storage", "syntax_keyword"),
            ("entity.name.type", "syntax_type"),
            ("support.type", "syntax_type"),
            ("entity.name.function", "syntax_function"),
            ("support.function", "syntax_function"),
            ("string", "syntax_string"),
            ("constant.numeric", "syntax_number"),
            ("comment", "syntax_comment"),
            ("entity.other.attribute-name", "syntax_attribute"),
            ("entity.name.tag", "syntax_keyword"),
            ("variable.annotation", "syntax_attribute"),
            ("variable", "syntax_variable"),
            ("constant", "syntax_constant"),
            ("markup.inserted", "syntax_inserted"),
            ("markup.deleted", "syntax_deleted"),
            ("markup.heading", "syntax_keyword"),
        ]
        .into_iter()
        .filter_map(|(scope, key)| Some((Scope::new(scope).ok()?, color(key)?)))
        .collect();
        let normal = color("text").unwrap_or(if dark { [0xe8, 0xe9, 0xf8, 255] } else { [0x2a, 0x25, 0x45, 255] });
        Self { rules, normal }
    }

    fn color(&self, scopes: &ScopeStack) -> Color {
        scopes
            .as_slice()
            .iter()
            .rev()
            .find_map(|scope| self.rules.iter().find(|(prefix, _)| prefix.is_prefix_of(*scope)).map(|(_, color)| *color))
            .unwrap_or(self.normal)
    }
}

/// Highlights a text line by line: the state carries from one line to the next.
pub struct Code {
    parser: ParseState,
    scopes: ScopeStack,
}

impl Code {
    pub fn new(language: &str) -> Option<Self> {
        let syntax = SYNTAXES.find_syntax_by_token(language)?;
        Some(Self { parser: ParseState::new(syntax), scopes: ScopeStack::new() })
    }

    /// Colored pieces of `line` (without its `\n`); `None` for a line too long to bother.
    pub fn line(&mut self, line: &str, palette: &Palette) -> Option<Vec<(Range<usize>, Color)>> {
        if line.len() > 4096 {
            return None;
        }
        let changes = self.parser.parse_line(&format!("{line}\n"), &SYNTAXES).ok()?;
        let mut spans: Vec<(Range<usize>, Color)> = Vec::new();
        let mut start = 0;
        let push = |range: Range<usize>, color: Color, spans: &mut Vec<(Range<usize>, Color)>| {
            if range.is_empty() {
                return;
            }
            match spans.last_mut() {
                Some((last, last_color)) if last.end == range.start && *last_color == color => last.end = range.end,
                _ => spans.push((range, color)),
            }
        };
        for (byte, change) in changes {
            let end = byte.min(line.len());
            push(start..end, self.color_now(palette), &mut spans);
            self.scopes.apply(&change).ok()?;
            start = end;
        }
        push(start..line.len(), self.color_now(palette), &mut spans);
        Some(spans)
    }

    fn color_now(&self, palette: &Palette) -> Color {
        palette.color(&self.scopes)
    }
}

/// Colors of every line of a text in `language`.
pub fn all(text: &str, language: &str, palette: &Palette) -> Vec<Option<Vec<(Range<usize>, Color)>>> {
    let Some(mut code) = Code::new(language) else { return Vec::new() };
    text.split('\n').map(|line| code.line(line, palette)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::languages::token;

    #[test]
    fn every_known_language_has_a_grammar() {
        let names = [
            "cs", "js", "ts", "py", "rs", "cpp", "c", "java", "kt", "go", "lua", "php", "rb", "sh", "bat", "sql", "json", "yaml", "toml", "ini", "xml",
            "html", "css", "scss", "md", "diff", "jsonl", "xaml", "cfg", "properties", "gradle", "cmake", "tex", "rst", "adoc", "gitignore", "vue", "svelte", "dart",
            "scala", "r", "pl", "hs", "fs", "pas", "asm", "proto", "graphql", "tf", "zig", "swift", "log", "slint",
        ];
        let missing: Vec<&str> = names.into_iter().filter(|name| token(name).and_then(Code::new).is_none()).collect();
        assert!(missing.is_empty(), "no grammar: {missing:?}");
    }

    #[test]
    fn code_gets_theme_colors() {
        let palette = Palette::from_theme(false);
        assert!(Code::new(token("csharp").unwrap()).is_some());
        assert!(Code::new(token("kotlin").unwrap()).is_some());
        let mut rust = Code::new(token("rs").unwrap()).unwrap();
        let spans = rust.line("let value = \"<tag>\";", &palette).unwrap();
        assert!(spans.len() > 2);
        assert_eq!(spans.last().unwrap().0.end, "let value = \"<tag>\";".len());
        assert!(spans.iter().any(|(_, color)| *color != spans[0].1));
    }
}

//! Scriptora's own text editor: one text, laid out line by line with parley and drawn into a picture.
//! - Every line of the source is one layout whose text is exactly that line, so a place in the text is a byte offset
//!   everywhere: the selection, the cursor and the edits run over the whole document, across lines and blocks.
//! - Markdown markup of a block (a paragraph, a table, a code block) is shown pale while the cursor is in it and hidden
//!   elsewhere: hidden text gets a near-zero size, so the other blocks never move. The marks of items and quotes are
//!   always drawn (a bullet, a box, a bar), and the cursor doesn't go among them.
//! - A row of a table is a layout per cell: the text wraps inside its column. A table wider than the window moves
//!   sideways by itself, under its own bar.
//! - Lines are laid out only when they come on screen; their heights sit in a Fenwick tree, unseen lines estimated.

mod blocks;
pub mod clipboard;
pub mod indent;
pub mod model;
mod paint;

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use parley::{
    Affinity, Alignment, AlignmentOptions, Cursor, FontContext, FontFamily, FontStyle, FontWeight, IndentOptions, InlineBox, InlineBoxKind, Layout,
    LayoutContext, LineHeight, OverflowWrap, Selection, StyleProperty, VerticalAlign,
};
use serde::{Deserialize, Serialize};
use slint::platform::Key;

use model::{Kind, Mark};
pub use paint::Color;

use crate::highlight;

/// What is open: the editor lays it out differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    Markdown,
    Code,
    Plain,
}

/// How a Markdown text is shown; code uses `Edit` for highlighted and `Markup` for plain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Edit,
    Markup,
    Read,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Colors {
    pub text: Color,
    pub muted: Color,
    pub accent: Color,
    pub accent_text: Color,
    pub surface: Color,
    pub surface_active: Color,
    pub border: Color,
    pub dark: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Style {
    pub family: String,
    /// Logical pixels, the zoom included.
    pub size: f32,
    pub unit: f32,
    pub scale: f32,
    pub wrap: bool,
    pub numbers: bool,
    /// Room at the left edge of the window (the contents of a note lie there), logical pixels.
    pub left: f32,
    /// Room above the first line and over the cursor's line (the buttons in the corners lie there), logical pixels.
    pub head: f32,
    /// Room kept under the cursor's line at the bottom of the window (the status lies there), logical pixels.
    pub foot: f32,
    pub colors: Colors,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            family: String::new(),
            size: 14.0,
            unit: 4.0,
            scale: 1.0,
            wrap: true,
            numbers: true,
            left: 0.0,
            head: 0.0,
            foot: 0.0,
            colors: Colors {
                text: [0x2a, 0x25, 0x45, 255],
                muted: [0x6b, 0x66, 0x90, 255],
                accent: [0xa6, 0x74, 0x0c, 255],
                accent_text: [255; 4],
                surface: [0xdc, 0xdb, 0xf3, 255],
                surface_active: [0xc8, 0xc5, 0xe8, 255],
                border: [0xc5, 0xc2, 0xe2, 255],
                dark: false,
            },
        }
    }
}

const MONO: &str = "Consolas, \"Cascadia Mono\", \"Courier New\", monospace";
const HIDDEN: f32 = 0.01;
/// A y of a rectangle drawn with a line, counted from the line's bottom: `BOTTOM + k` is `k` below it.
const BOTTOM: f32 = 1.0e7;
const TAB: usize = 4;
/// Room left and right of a cell's text, in sizes of the font.
const CELL_PAD: f32 = 0.6;
/// The narrowest a column with long text gets before the table starts moving sideways, in sizes of the font.
const CELL_LEAST: f32 = 9.0;

type Runs = Vec<(Range<usize>, StyleProperty<'static, Color>)>;
/// x0, y0, x1, y1.
type Area = (f32, f32, f32, f32);

/// Something drawn with a line besides its text, in the line's own coordinates.
enum Draw {
    Rect { x0: f32, y0: f32, x1: f32, y1: f32, color: Color, radius: f32 },
    Ring { cx: f32, cy: f32, radius: f32, stroke: f32, color: Color },
    /// A task's box, looking as the check boxes of the settings do.
    Task { x: f32, y: f32, side: f32, checked: bool },
}

/// A cell of a table's row.
struct Cell {
    layout: Layout<Color>,
    /// Its text in the line.
    range: Range<usize>,
    /// Where the text starts, from the left of the table.
    x: f32,
}

/// What a line that is a row of a table has besides: `x` of its line is the left of the table.
struct Row {
    /// The first line of the table: the key of how far the table is moved.
    first: usize,
    cells: Vec<Cell>,
    /// The right edges of the columns.
    edges: Vec<f32>,
    /// The width of the table and how much of it fits the window.
    width: f32,
    shown: f32,
    /// The bar under the last row of a table that doesn't fit.
    bar: Option<Area>,
}

/// A laid-out line of the text.
struct LineBox {
    layout: Layout<Color>,
    /// Where the text starts, from the left of the text column.
    x: f32,
    /// Room above the text inside the line.
    top: f32,
    height: f32,
    under: Vec<Draw>,
    /// A task's box: clicking it ticks the task. Line coordinates.
    check: Option<(f32, f32, f32, f32)>,
    /// Laid out as the block with the cursor (its markup shown).
    active: bool,
    row: Option<Row>,
}

/// Places inside a line: bytes of the line, pixels from the line's top and from the left of the text column. `slide`:
/// how far the table is moved.
impl LineBox {
    /// The layout byte `at` is in, its left and the byte it starts from.
    fn part(&self, at: usize, slide: f32) -> (&Layout<Color>, f32, Range<usize>) {
        match self.row.as_ref().and_then(|row| row.cells.iter().find(|cell| at <= cell.range.end).or(row.cells.last())) {
            Some(cell) => (&cell.layout, self.x + cell.x - slide, cell.range.clone()),
            None => (&self.layout, self.x, 0..usize::MAX),
        }
    }

    /// x, top and bottom of the cursor at `at`.
    fn caret(&self, at: usize, slide: f32) -> Area {
        let (layout, left, range) = self.part(at, slide);
        let geometry = Cursor::from_byte_index(layout, at.clamp(range.start, range.end) - range.start, Affinity::Downstream).geometry(layout, 1.0);
        let x = left + geometry.x0 as f32;
        (x, self.top + geometry.y0 as f32, x, self.top + geometry.y1 as f32)
    }

    fn hit(&self, x: f32, y: f32, slide: f32) -> usize {
        let y = y - self.top;
        let find = |layout: &Layout<Color>, x: f32| Cursor::from_point(layout, x, y.clamp(0.0, (layout.height() - 0.5).max(0.0))).index();
        match self.row.as_ref().filter(|row| !row.cells.is_empty()) {
            Some(row) => {
                let x = x - self.x + slide;
                let cell = &row.cells[row.edges.partition_point(|&edge| edge < x).min(row.cells.len() - 1)];
                cell.range.start + find(&cell.layout, x - cell.x).min(cell.range.len())
            }
            None => find(&self.layout, x - self.x),
        }
    }

    /// The areas of the text between two bytes.
    fn areas(&self, range: Range<usize>, slide: f32) -> Vec<Area> {
        let mut areas = Vec::new();
        let mut add = |layout: &Layout<Color>, left: f32, a: usize, b: usize| {
            if a < b {
                let marked = Selection::new(Cursor::from_byte_index(layout, a, Affinity::Downstream), Cursor::from_byte_index(layout, b, Affinity::Upstream));
                for (rect, _) in marked.geometry(layout) {
                    areas.push((left + rect.x0 as f32, self.top + rect.y0 as f32, left + rect.x1 as f32, self.top + rect.y1 as f32));
                }
            }
        };
        match &self.row {
            Some(row) => {
                for cell in &row.cells {
                    let (a, b) = (range.start.max(cell.range.start), range.end.min(cell.range.end));
                    add(&cell.layout, self.x + cell.x - slide, a.saturating_sub(cell.range.start), b.saturating_sub(cell.range.start));
                }
            }
            None => add(&self.layout, self.x, range.start, range.end),
        }
        areas
    }
}

/// Prefix sums of line heights.
#[derive(Default)]
struct Heights {
    values: Vec<f32>,
    tree: Vec<f64>,
    /// Room above the first line.
    lead: f64,
}

impl Heights {
    fn rebuild(&mut self) {
        let n = self.values.len();
        self.tree = vec![0.0; n + 1];
        for at in 1..=n {
            self.tree[at] += self.values[at - 1] as f64;
            let parent = at + (at & at.wrapping_neg());
            if parent <= n {
                let carried = self.tree[at];
                self.tree[parent] += carried;
            }
        }
    }

    fn set(&mut self, index: usize, value: f32) {
        let delta = (value - self.values[index]) as f64;
        if delta == 0.0 {
            return;
        }
        self.values[index] = value;
        let mut at = index + 1;
        while at < self.tree.len() {
            self.tree[at] += delta;
            at += at & at.wrapping_neg();
        }
    }

    /// The top of line `index`.
    fn before(&self, index: usize) -> f64 {
        let mut sum = self.lead;
        let mut at = index.min(self.values.len());
        while at > 0 {
            sum += self.tree[at];
            at -= at & at.wrapping_neg();
        }
        sum
    }

    fn total(&self) -> f64 {
        self.before(self.values.len())
    }

    /// The line at height `y`.
    fn find(&self, y: f64) -> usize {
        let n = self.values.len();
        if n == 0 {
            return 0;
        }
        let mut position = 0usize;
        let mut remaining = y - self.lead;
        let mut step = n.next_power_of_two();
        while step > 0 {
            let next = position + step;
            if next <= n && self.tree[next] <= remaining {
                position = next;
                remaining -= self.tree[next];
            }
            step >>= 1;
        }
        position.min(n - 1)
    }
}

/// One edit of the text: what was at `at` and what is there now.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Change {
    at: usize,
    removed: String,
    inserted: String,
}

/// One step of undo: changes made together, and the selection before and after.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Step {
    changes: Vec<Change>,
    before: (usize, usize),
    after: (usize, usize),
    typing: bool,
    /// A letter typed soon after belongs to the same step; in another window or tab nothing is soon after.
    #[serde(skip)]
    when: Option<Instant>,
}

/// What Ctrl+Z and Ctrl+Y give back: a tab takes it along to another window.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct History {
    undo: Vec<Step>,
    redo: Vec<Step>,
}

/// A block of the text the mouse can carry to another place while Alt is held.
struct Held {
    lines: Range<usize>,
    /// The button went down on it at this place of the text: let go without moving, the cursor comes there.
    pressed: Option<usize>,
    /// It is being carried, and there it would go.
    to: Option<blocks::Place>,
}

/// What the mouse does with a block, for its cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    None,
    Near,
    Carried,
}

/// The columns of a table that isn't being edited.
struct Table {
    first: usize,
    /// Widths of the text in the columns.
    columns: Vec<f32>,
    /// From the left of the text column: a wide table goes into the margins too.
    x: f32,
    width: f32,
    shown: f32,
}

/// The widths of columns in `room`: each as wide as its text while that fits; then the short ones stay whole and the
/// long ones share what is left, none narrower than `least` (then the table comes out wider than `room`).
fn fit_columns(natural: &[f32], least: &[f32], room: f32) -> Vec<f32> {
    let mut widths = natural.to_vec();
    if natural.iter().sum::<f32>() <= room {
        return widths;
    }
    let mut open: Vec<usize> = (0..natural.len()).collect();
    let mut left = room;
    while !open.is_empty() {
        let share = left / open.len() as f32;
        // A column that is settled changes the share of the others.
        let settled = open.iter().position(|&i| natural[i] <= share).map(|at| (at, natural[open[at]]));
        let settled = settled.or_else(|| open.iter().position(|&i| least[i] >= share).map(|at| (at, least[open[at]])));
        match settled {
            Some((at, width)) => {
                widths[open.remove(at)] = width;
                left -= width;
            }
            None => {
                open.iter().for_each(|&i| widths[i] = share);
                break;
            }
        }
    }
    widths
}

/// What came out of typing by itself: the space after a mark, the dash of two hyphens. Backspace right after gives back
/// what was typed.
struct Shorthand {
    range: Range<usize>,
    typed: String,
}

/// What a key or a click did, for the window around the editor.
#[derive(Default, Debug)]
pub struct Outcome {
    pub handled: bool,
    pub edited: bool,
}

pub struct Rendered {
    pub picture: slint::SharedPixelBuffer<slint::Rgba8Pixel>,
    /// Logical pixels.
    pub content_height: f32,
    pub scroll: f32,
    /// x, y, height of the cursor in the picture, logical pixels.
    pub caret: Option<(f32, f32, f32)>,
}

pub struct Editor {
    text: String,
    starts: Vec<usize>,
    look: Look,
    view: View,
    readonly: bool,
    highlight: Option<&'static str>,
    style: Style,
    width: f32,
    height: f32,
    scroll: f64,
    scroll_x: f32,
    heights: Heights,
    cache: Vec<Option<Rc<LineBox>>>,
    outline: model::Outline,
    colors: Vec<Option<Rc<Vec<(Range<usize>, Color)>>>>,
    blocks_code: HashMap<u64, Rc<Vec<Option<Vec<(Range<usize>, Color)>>>>>,
    tables: HashMap<u32, Rc<Table>>,
    numbers: HashMap<usize, Rc<Layout<Color>>>,
    anchor: usize,
    focus: usize,
    goal: Option<f32>,
    active: Option<u32>,
    dragging: bool,
    /// Where the mouse is held, pixels of the picture, and whether it went away from where it was pressed.
    pointer: (f32, f32),
    moved: bool,
    /// The bar of a table is held: the table's first line, how much of the bar a pixel of the mouse is.
    sliding: Option<(usize, f32)>,
    /// How far wide tables are moved, by their first line.
    slides: HashMap<usize, f32>,
    clicks: (Instant, f32, f32, u32),
    /// Two hyphens become a dash (texts and notes, not other files).
    dashes: bool,
    shorthand: Option<Shorthand>,
    finder: Option<regex::Regex>,
    /// The selection is a match found: the markup around it stays hidden.
    quiet: bool,
    unit: String,
    held: Option<Held>,
    /// The paragraphs of a plain text, found when a block of it is looked for.
    paragraphs: Option<Vec<model::Line>>,
    history: History,
    pending: Vec<(Range<usize>, String)>,
    fonts: FontContext,
    layouts: LayoutContext<Color>,
    glyphs: paint::Glyphs,
    mono_width: f32,
    palette: Option<(bool, Rc<highlight::Palette>)>,
    reveal: bool,
    /// The cursor went to a line above, to one below: there it keeps clear of the edge of the window and what lies there.
    clear: (bool, bool),
}

fn starts_of(text: &str) -> Vec<usize> {
    std::iter::once(0).chain(text.match_indices('\n').map(|(at, _)| at + 1)).collect()
}

fn key(k: Key) -> char {
    k.into()
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Text that is not seen and takes no room.
fn hide(range: Range<usize>, runs: &mut Runs) {
    if !range.is_empty() {
        runs.push((range.clone(), StyleProperty::FontSize(HIDDEN)));
        runs.push((range.clone(), StyleProperty::Brush([0; 4])));
        runs.push((range, StyleProperty::LetterSpacing(0.0)));
    }
}

/// Strong, emphasis, code, links and strikethrough of `text` from byte `from` on; their markup pale or hidden.
fn style_inline(text: &str, from: usize, font_size: f32, colors: &Colors, show: bool, runs: &mut Runs) {
    for mark in model::inline(text, from.min(text.len())) {
        for range in mark.markup {
            if show { runs.push((range, StyleProperty::Brush(pale(colors)))) } else { hide(range, runs) }
        }
        let range = mark.range;
        match mark.mark {
            Mark::Strong => runs.push((range, StyleProperty::FontWeight(FontWeight::BOLD))),
            Mark::Emphasis => runs.push((range, StyleProperty::FontStyle(FontStyle::Italic))),
            Mark::Strike => runs.push((range, StyleProperty::Strikethrough(true))),
            Mark::Code => {
                runs.push((range.clone(), StyleProperty::FontFamily(FontFamily::Source(MONO.into()))));
                runs.push((range.clone(), StyleProperty::FontSize(font_size * 0.92)));
                runs.push((range, StyleProperty::Brush(colors.accent)));
            }
            Mark::Link => {
                runs.push((range.clone(), StyleProperty::Brush(colors.accent)));
                runs.push((range, StyleProperty::Underline(true)));
            }
        }
    }
}

fn pale(colors: &Colors) -> Color {
    let mut pale = colors.muted;
    pale[3] = 200;
    pale
}

impl Editor {
    pub fn new() -> Self {
        #[cfg(not(test))]
        let fonts = FontContext { collection: slint::fontique_012::shared_collection(), source_cache: Default::default() };
        // The window's collection belongs to one thread, the tests run in several.
        #[cfg(test)]
        let fonts = FontContext::new();
        let mut editor = Self {
            text: String::new(),
            starts: vec![0],
            look: Look::Plain,
            view: View::Edit,
            readonly: false,
            highlight: None,
            style: Style::default(),
            width: 1.0,
            height: 1.0,
            scroll: 0.0,
            scroll_x: 0.0,
            heights: Heights::default(),
            cache: Vec::new(),
            outline: model::Outline::default(),
            colors: Vec::new(),
            blocks_code: HashMap::new(),
            tables: HashMap::new(),
            numbers: HashMap::new(),
            anchor: 0,
            focus: 0,
            goal: None,
            active: None,
            dragging: false,
            pointer: (0.0, 0.0),
            moved: false,
            sliding: None,
            slides: HashMap::new(),
            clicks: (Instant::now() - Duration::from_secs(10), 0.0, 0.0, 0),
            dashes: false,
            shorthand: None,
            finder: None,
            quiet: false,
            unit: "    ".into(),
            held: None,
            paragraphs: None,
            history: History::default(),
            pending: Vec::new(),
            fonts,
            layouts: LayoutContext::new(),
            glyphs: paint::Glyphs::default(),
            mono_width: 8.0,
            palette: None,
            reveal: false,
            clear: (false, false),
        };
        editor.reset_lines();
        editor
    }

    // ---- What is open ----

    /// A new text: the cursor at `selection`, the history empty.
    pub fn load(&mut self, text: String, look: Look, view: View, readonly: bool, highlight: Option<&'static str>, selection: (usize, usize)) {
        self.text = text;
        self.look = look;
        self.view = view;
        self.readonly = readonly;
        self.highlight = highlight;
        self.unit = if look == Look::Markdown { "  ".into() } else { indent::unit(&self.text) };
        self.history = History::default();
        self.pending.clear();
        self.blocks_code.clear();
        self.anchor = self.clamp(selection.0);
        self.focus = self.clamp(selection.1);
        self.goal = None;
        self.scroll = 0.0;
        self.scroll_x = 0.0;
        self.slides.clear();
        self.sliding = None;
        self.dragging = false;
        self.held = None;
        self.shorthand = None;
        self.quiet = false;
        self.reset_lines();
        self.active = self.block_at(self.focus);
        self.reveal = true;
        self.clear = (false, false);
    }

    /// The same text after a change made outside: the cursor and the scroll stay near.
    pub fn reload(&mut self, text: String) {
        let selection = (self.anchor, self.focus);
        let place = self.place();
        let (look, view, readonly, highlight) = (self.look, self.view, self.readonly, self.highlight);
        self.load(text, look, view, readonly, highlight, selection);
        self.set_place(place);
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    pub fn take_history(&mut self) -> History {
        std::mem::take(&mut self.history)
    }

    /// The history of this very text, right after it is loaded.
    pub fn set_history(&mut self, history: History) {
        self.history = history;
    }

    /// Another text in one step of the history («replace all»); the cursor and the scroll stay near.
    pub fn rewrite(&mut self, text: &str) {
        let (keep, place) = ((self.anchor, self.focus), self.place());
        self.change_to(text, keep);
        self.set_place(place);
    }

    fn change_to(&mut self, text: &str, after: (usize, usize)) {
        let same = |pair: &(u8, u8)| pair.0 == pair.1;
        let (old, new) = (self.text.as_bytes(), text.as_bytes());
        let mut start = old.iter().copied().zip(new.iter().copied()).take_while(same).count();
        while !self.text.is_char_boundary(start) || !text.is_char_boundary(start) {
            start -= 1;
        }
        let mut end = old[start..].iter().rev().copied().zip(new[start..].iter().rev().copied()).take_while(same).count();
        while !self.text.is_char_boundary(old.len() - end) || !text.is_char_boundary(new.len() - end) {
            end -= 1;
        }
        self.apply(vec![(start..old.len() - end, text[start..new.len() - end].to_owned())], after, false);
    }

    /// What is at the top of the window: the line and how far into it, logical pixels.
    pub fn place(&self) -> (usize, f32) {
        let top = self.heights.find(self.scroll);
        (top, (self.scroll - self.heights.before(top)) as f32 / self.style.scale)
    }

    /// The text is opened where it was left, wherever the cursor is.
    pub fn set_place(&mut self, (line, into): (usize, f32)) {
        let line = line.min(self.starts.len() - 1);
        self.ensure(line);
        self.restore((line, (into * self.style.scale) as f64));
        self.reveal = false;
    }

    /// The same text shown as another kind of file (`.txt` became `.md`): the cursor and the history stay.
    pub fn set_look(&mut self, look: Look, view: View, highlight: Option<&'static str>) {
        if self.look == look {
            self.set_view(view, highlight);
            return;
        }
        let held = self.hold();
        self.held = None;
        self.look = look;
        self.view = view;
        self.highlight = highlight;
        self.unit = if look == Look::Markdown { "  ".into() } else { indent::unit(&self.text) };
        self.blocks_code.clear();
        self.numbers.clear();
        self.goal = None;
        self.scroll_x = 0.0;
        self.shorthand = None;
        self.reset_lines();
        self.restore(held);
        self.active = self.block_at(self.focus);
    }

    /// What is at the top of the window, to keep it there when the heights change: the line and how far into it.
    fn hold(&self) -> (usize, f64) {
        if self.scroll <= 0.0 {
            return (0, f64::NEG_INFINITY);
        }
        let top = self.heights.find(self.scroll);
        (top, self.scroll - self.heights.before(top))
    }

    fn restore(&mut self, (top, into): (usize, f64)) {
        let height = self.heights.values.get(top).copied().unwrap_or(0.0) as f64;
        self.scroll = (self.heights.before(top) + into.min(height)).max(0.0);
    }

    pub fn set_view(&mut self, view: View, highlight: Option<&'static str>) {
        if self.view == view && self.highlight == highlight {
            return;
        }
        let held = self.hold();
        self.held = None;
        self.view = view;
        self.highlight = highlight;
        self.shorthand = None;
        if highlight.is_none() {
            self.colors.iter_mut().for_each(|c| *c = None);
        }
        self.invalidate_all();
        self.restore(held);
        self.active = self.block_at(self.focus);
    }

    pub fn set_style(&mut self, style: Style) {
        if self.style == style {
            return;
        }
        self.palette = None;
        self.blocks_code.clear();
        // Another theme: the lines are drawn again and stay where they are.
        if (Style { colors: self.style.colors.clone(), ..style.clone() }) == self.style {
            self.style = style;
            self.cache.iter_mut().for_each(|line| *line = None);
            self.numbers.clear();
            return;
        }
        let held = self.hold();
        let scale_changed = self.style.scale != style.scale || self.style.size != style.size;
        self.style = style;
        self.heights.lead = (self.style.head * self.style.scale) as f64;
        if scale_changed {
            self.glyphs = paint::Glyphs::default();
        }
        self.measure_mono();
        self.invalidate_all();
        self.restore(held);
    }

    pub fn set_dashes(&mut self, on: bool) {
        self.dashes = on;
    }

    /// The size of the picture, logical pixels.
    pub fn set_viewport(&mut self, width: f32, height: f32) {
        let width = (width * self.style.scale).round().max(1.0);
        let height = (height * self.style.scale).round().max(1.0);
        if width != self.width {
            let held = self.hold();
            self.width = width;
            self.invalidate_all();
            self.restore(held);
        }
        self.height = height;
    }

    /// Scrolled from outside (the wheel, the bar), logical pixels from the top.
    pub fn set_scroll(&mut self, scroll: f32) {
        self.scroll_to(scroll as f64 * self.style.scale as f64);
    }

    /// The height of a line is only guessed until it is laid out. Going up, the lines that come in at the top are laid
    /// out at once, and the scroll takes in how wrong the guess was: what is seen already moves evenly.
    fn scroll_to(&mut self, to: f64) {
        let mut to = to.max(0.0);
        if to < self.scroll && self.scroll - to < self.height as f64 * 2.0 {
            let mut line = self.heights.find(self.scroll);
            while line > 0 && self.heights.before(line) > to {
                line -= 1;
                let guess = self.heights.values[line];
                self.ensure(line);
                to += (self.heights.values[line] - guess) as f64;
            }
        }
        self.scroll = to.max(0.0);
    }

    /// Colors of the lines of code, from the highlighter; `None` lines stay plain.
    pub fn set_colors(&mut self, colors: Vec<Option<Vec<(Range<usize>, Color)>>>) {
        if colors.len() != self.starts.len() {
            return;
        }
        for (index, fresh) in colors.into_iter().enumerate() {
            let same = match (&self.colors[index], &fresh) {
                (Some(old), Some(new)) => **old == *new,
                (None, None) => true,
                _ => false,
            };
            if !same {
                self.colors[index] = fresh.map(Rc::new);
                self.cache[index] = None;
            }
        }
    }

    /// Edits made since the last call, in order: for the document kept outside.
    pub fn take_edits(&mut self) -> Vec<(Range<usize>, String)> {
        std::mem::take(&mut self.pending)
    }

    pub fn selection(&self) -> (usize, usize) {
        (self.anchor, self.focus)
    }

    pub fn set_selection(&mut self, anchor: usize, focus: usize) {
        self.anchor = self.clamp(anchor);
        self.focus = self.clamp(focus);
        self.goal = None;
        self.quiet = false;
        self.reveal = true;
        self.activate();
    }

    // ---- Search ----

    /// What is looked for: every match on screen is marked. The matches are found line by line as they are drawn, so it
    /// doesn't matter how long the text is.
    pub fn set_finder(&mut self, finder: Option<regex::Regex>) {
        self.finder = finder;
        if self.finder.is_none() && std::mem::take(&mut self.quiet) {
            self.activate();
        }
    }

    /// Shows a match: selected, clear of the corners. The markup of its block comes out only when the match is in it.
    pub fn show_match(&mut self, start: usize, end: usize) {
        self.anchor = self.clamp(start);
        self.focus = self.clamp(end);
        self.goal = None;
        self.quiet = true;
        self.reveal = true;
        self.clear = (true, true);
        self.activate();
        let line = self.line_of(self.anchor);
        let boxed = self.ensure(line);
        let from = self.starts[line];
        let seen: f32 = boxed.areas(self.anchor - from..self.focus.min(self.line_end(line)) - from, 0.0).iter().map(|area| area.2 - area.0).sum();
        if seen < 1.0 {
            self.quiet = false;
            self.activate();
            return;
        }
        // In a table moved sideways the match may be out of sight.
        if let Some(row) = &boxed.row {
            let (x, ..) = boxed.caret(self.focus - from, 0.0);
            let slide = self.slide(&boxed);
            let place = x - boxed.x;
            if place - slide > row.shown || place - slide < self.base_size() * 2.0 {
                self.slides.insert(row.first, (place - row.shown / 2.0).clamp(0.0, row.width - row.shown));
            }
        }
    }

    pub fn selected_text(&self) -> &str {
        let (a, b) = self.ordered();
        &self.text[a..b]
    }

    /// Line and column of the cursor, from 1.
    pub fn position(&self) -> (usize, usize) {
        let line = self.line_of(self.focus);
        let column = self.text[self.starts[line]..self.focus].chars().count();
        (line + 1, column + 1)
    }

    pub fn headings(&self) -> Vec<model::Heading> {
        if self.look != Look::Markdown {
            return Vec::new();
        }
        model::headings(&self.outline, (0..self.starts.len()).map(|i| self.line_text(i)))
    }

    /// Scrolls so that line `line` is at the top, under what lies there.
    pub fn show_line(&mut self, line: usize) {
        let line = line.min(self.starts.len() - 1);
        self.quiet = false;
        self.ensure(line);
        self.scroll = self.heights.before(line) - self.heights.lead;
        self.anchor = self.starts[line] + self.hidden_head(line);
        self.focus = self.anchor;
        self.activate();
    }

    /// The first line on screen, below what lies over the text at the top.
    pub fn top_line(&self) -> usize {
        self.heights.find(self.scroll + self.heights.lead + 2.0)
    }

    // ---- Lines ----

    fn clamp(&self, at: usize) -> usize {
        self.text.floor_char_boundary(at.min(self.text.len()))
    }

    fn ordered(&self) -> (usize, usize) {
        (self.anchor.min(self.focus), self.anchor.max(self.focus))
    }

    fn line_of(&self, at: usize) -> usize {
        self.starts.partition_point(|&start| start <= at).saturating_sub(1)
    }

    fn line_end(&self, line: usize) -> usize {
        self.starts.get(line + 1).map_or(self.text.len(), |next| next - 1)
    }

    fn line_text(&self, line: usize) -> &str {
        &self.text[self.starts[line]..self.line_end(line)]
    }

    fn kind(&self, line: usize) -> Kind {
        match self.look {
            Look::Markdown => self.outline.lines.get(line).map_or(Kind::Text, |l| l.kind),
            _ => Kind::Code,
        }
    }

    fn block_at(&self, at: usize) -> Option<u32> {
        if self.look != Look::Markdown || self.view != View::Edit || self.quiet {
            return None;
        }
        self.outline.lines.get(self.line_of(at)).map(|line| line.block)
    }

    /// How many bytes at the start of a line are not text to go through: they are drawn as a bullet, a box or a bar, or
    /// are only an indent.
    fn hidden_head(&self, line: usize) -> usize {
        if self.look != Look::Markdown || self.view != View::Edit {
            return 0;
        }
        match self.kind(line) {
            Kind::Item { indent, ordered: true, task: None, .. } | Kind::More { indent, .. } => indent as usize,
            Kind::Item { indent, marker, .. } => (indent + marker) as usize,
            Kind::Quote { prefix, .. } => prefix as usize,
            _ => 0,
        }
    }

    /// The nearest place for the cursor at or after `at`.
    fn settle(&self, at: usize) -> usize {
        let line = self.line_of(at);
        at.max(self.starts[line] + self.hidden_head(line))
    }

    /// Going left from the first letter of a line leads to the end of the line above, over the hidden mark.
    fn over_head(&self, at: usize) -> usize {
        let line = self.line_of(at);
        let head = self.starts[line] + self.hidden_head(line);
        if at < head && self.focus <= head && line > 0 && self.line_of(self.focus) == line { self.starts[line] - 1 } else { at }
    }

    fn is_active(&self, line: usize) -> bool {
        match (self.look, self.view) {
            (Look::Markdown, View::Markup) => true,
            (Look::Markdown, View::Edit) => self.active.is_some() && self.outline.lines.get(line).map(|l| l.block) == self.active,
            _ => false,
        }
    }

    fn reset_lines(&mut self) {
        self.starts = starts_of(&self.text);
        let count = self.starts.len();
        self.cache = vec![None; count];
        self.colors = vec![None; count];
        self.outline = if self.look == Look::Markdown { model::outline((0..count).map(|i| self.line_text(i))) } else { model::Outline::default() };
        self.tables.clear();
        self.paragraphs = None;
        self.heights.values = (0..count).map(|i| self.estimate(i)).collect();
        self.heights.rebuild();
    }

    fn invalidate_all(&mut self) {
        self.cache.iter_mut().for_each(|line| *line = None);
        self.tables.clear();
        self.numbers.clear();
        self.heights.values = (0..self.starts.len()).map(|i| self.estimate(i)).collect();
        self.heights.rebuild();
    }

    fn invalidate_block(&mut self, block: u32) {
        if self.look != Look::Markdown {
            return;
        }
        self.tables.remove(&block);
        let lines: Vec<usize> = self.outline.lines.iter().enumerate().filter(|(_, l)| l.block == block).map(|(i, _)| i).collect();
        for line in lines {
            self.cache[line] = None;
        }
    }

    /// The block with the cursor shows its markup; switching blocks lays both out again.
    fn activate(&mut self) {
        if self.dragging {
            return;
        }
        let block = self.block_at(self.focus);
        if block != self.active {
            let old = self.active;
            self.active = block;
            if let Some(old) = old {
                self.invalidate_block(old);
            }
            if let Some(block) = block {
                self.invalidate_block(block);
            }
        }
    }

    fn base_size(&self) -> f32 {
        self.style.size * self.style.scale
    }

    fn line_height(&self, mono: bool) -> f32 {
        self.base_size() * if mono { 1.45 } else { 1.55 }
    }

    fn mono_look(&self) -> bool {
        self.look != Look::Markdown
    }

    fn estimate(&self, line: usize) -> f32 {
        let height = self.line_height(self.mono_look());
        if !self.style.wrap {
            return height;
        }
        let chars = (self.line_end(line) - self.starts[line]) as f32;
        let per_line = (self.column_width() / (self.base_size() * 0.55)).max(10.0);
        height * (chars / per_line).ceil().max(1.0)
    }

    fn measure_mono(&mut self) {
        let size = self.base_size();
        let mut builder = self.layouts.ranged_builder(&mut self.fonts, "0000000000", 1.0, true);
        builder.push_default(StyleProperty::FontFamily(FontFamily::Source(MONO.into())));
        builder.push_default(StyleProperty::FontSize(size));
        let mut layout: Layout<Color> = builder.build("0000000000");
        layout.break_all_lines(None);
        self.mono_width = (layout.width() / 10.0).max(1.0);
    }

    // ---- Geometry, pixels ----

    fn unit_px(&self) -> f32 {
        self.style.unit * self.style.scale
    }

    fn gutter(&self) -> f32 {
        if self.look == Look::Code && self.style.numbers {
            let digits = self.starts.len().to_string().len().max(2) as f32;
            digits * self.mono_width + self.unit_px() * 4.0
        } else {
            0.0
        }
    }

    fn column_left(&self) -> f32 {
        match self.look {
            Look::Markdown => ((self.width - self.column_width()) / 2.0).max(self.unit_px() * 4.0).max(self.style.left * self.style.scale),
            _ => self.unit_px() * 4.0 + self.gutter(),
        }
    }

    fn column_width(&self) -> f32 {
        let unit = self.unit_px();
        match self.look {
            Look::Markdown => (self.width - unit * 6.0 - (self.style.left * self.style.scale).max(unit * 6.0)).min(self.base_size() * 46.0).max(unit * 20.0),
            _ => (self.width - unit * 8.0 - self.gutter()).max(unit * 20.0),
        }
    }

    // ---- Laying out ----

    fn palette(&mut self) -> Rc<highlight::Palette> {
        let dark = self.style.colors.dark;
        if let Some((d, palette)) = &self.palette
            && *d == dark
        {
            return palette.clone();
        }
        let palette = Rc::new(highlight::Palette::from_theme(dark));
        self.palette = Some((dark, palette.clone()));
        palette
    }

    /// Colors of the lines of a Markdown code block, by line of the block.
    fn block_colors(&mut self, block: u32, first: usize) -> Option<Rc<Vec<Option<Vec<(Range<usize>, Color)>>>>> {
        let language = self.outline.language(block)?.to_owned();
        let token = crate::text::languages::token(&language).unwrap_or(language.as_str()).to_owned();
        let mut last = first;
        while last + 1 < self.starts.len() && self.outline.lines[last + 1].block == block && self.outline.lines[last + 1].kind == Kind::Code {
            last += 1;
        }
        let body = self.text[self.starts[first]..self.line_end(last)].to_owned();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (token.as_str(), body.as_str(), self.style.colors.dark).hash(&mut hasher);
        let key = hasher.finish();
        if let Some(found) = self.blocks_code.get(&key) {
            return Some(found.clone());
        }
        let palette = self.palette();
        let colors = Rc::new(highlight::all(&body, &token, &palette));
        if self.blocks_code.len() > 256 {
            self.blocks_code.clear();
        }
        self.blocks_code.insert(key, colors.clone());
        Some(colors)
    }

    /// The text of a cell, wrapped at `width`.
    fn cell(&mut self, text: &str, header: bool, width: Option<f32>) -> Layout<Color> {
        let size = self.base_size();
        let colors = self.style.colors.clone();
        let mut runs = Runs::new();
        style_inline(text, 0, size, &colors, false, &mut runs);
        let family = format!("\"{}\", sans-serif", self.style.family);
        let mut builder = self.layouts.ranged_builder(&mut self.fonts, text, 1.0, true);
        builder.push_default(StyleProperty::FontFamily(FontFamily::Source(family.into())));
        builder.push_default(StyleProperty::FontSize(size));
        builder.push_default(StyleProperty::Brush(colors.text));
        builder.push_default(StyleProperty::LineHeight(LineHeight::FontSizeRelative(1.55)));
        builder.push_default(StyleProperty::UnderlineBrush(Some(colors.accent)));
        builder.push_default(StyleProperty::OverflowWrap(OverflowWrap::BreakWord));
        if header {
            builder.push_default(StyleProperty::FontWeight(FontWeight::BOLD));
        }
        for (range, property) in runs {
            if !range.is_empty() {
                builder.push(property, range);
            }
        }
        let mut layout: Layout<Color> = builder.build(text);
        layout.break_all_lines(width);
        layout.align(Alignment::Start, AlignmentOptions::default());
        layout
    }

    fn table(&mut self, block: u32) -> Rc<Table> {
        if let Some(table) = self.tables.get(&block) {
            return table.clone();
        }
        let rows: Vec<(usize, bool)> = self
            .outline
            .lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.block == block)
            .filter_map(|(i, l)| match l.kind {
                Kind::Row { header } => Some((i, header)),
                _ => None,
            })
            .collect();
        let size = self.base_size();
        let mut natural: Vec<f32> = Vec::new();
        let mut least: Vec<f32> = Vec::new();
        for &(line, header) in &rows {
            let text = self.line_text(line).to_owned();
            for (column, range) in model::cells(&text).into_iter().enumerate() {
                let layout = self.cell(&text[range], header, None);
                if natural.len() <= column {
                    natural.push(0.0);
                    least.push(0.0);
                }
                // A pixel more than measured: the same text must not wrap in it.
                let width = layout.width().ceil() + 1.0;
                natural[column] = natural[column].max(width);
                least[column] = least[column].max((layout.calculate_content_widths().min.ceil() + 1.0).min(size * CELL_LEAST).min(width));
            }
        }
        let pads = natural.len() as f32 * size * CELL_PAD * 2.0;
        let column = self.column_width();
        // A wide table takes the margins of the page too, up to a little before the edges of the window.
        let margin = self.unit_px() * 12.0;
        let left = margin.max(self.style.left * self.style.scale);
        let room = column.max(self.width - left - margin);
        let columns = fit_columns(&natural, &least, room - pads);
        let width = columns.iter().sum::<f32>() + pads;
        let shown = width.min(room);
        let x = if shown > column { (((self.width - shown) / 2.0).max(left) - self.column_left()).min(0.0).round() } else { 0.0 };
        let table = Rc::new(Table { first: rows.first().map_or(0, |row| row.0), columns, x, width, shown });
        self.tables.insert(block, table.clone());
        table
    }

    /// A row of a table: a layout for every cell, the grid around them.
    fn build_row(&mut self, line: usize, text: &str, header: bool) -> LineBox {
        let block = self.outline.lines[line].block;
        let table = self.table(block);
        let colors = self.style.colors.clone();
        let (size, unit) = (self.base_size(), self.unit_px());
        let pad = size * CELL_PAD;
        let top = size * 0.3;
        let mut text_height = self.line_height(false);
        let mut cells = Vec::new();
        let mut edges = Vec::new();
        let mut left = 0.0;
        let mut ranges = model::cells(text).into_iter();
        for &width in &table.columns {
            if let Some(range) = ranges.next() {
                let layout = self.cell(&text[range.clone()], header, Some(width));
                text_height = text_height.max(layout.height());
                cells.push(Cell { layout, range, x: left + pad });
            }
            left += width + pad * 2.0;
            edges.push(left);
        }
        let last = !self.outline.lines[line + 1..].iter().take_while(|next| next.block == block).any(|next| matches!(next.kind, Kind::Row { .. }));
        let grid = text_height + top * 2.0;
        let bar = (last && table.width > table.shown + 0.5).then(|| {
            let y = grid + unit * 1.5;
            (table.x, y, table.x + table.shown, y + unit * 1.5)
        });
        let height = grid + if bar.is_some() { unit * 4.0 } else { 0.0 };
        // The grid: a line over every row and under the last one, lines between the columns.
        let down = if last { grid } else { grid + 1.0 };
        let stroke = (unit * 0.25).max(1.0);
        let mut under = Vec::new();
        let mut rect = |x0: f32, y0: f32, x1: f32, y1: f32, color: Color| under.push(Draw::Rect { x0, y0, x1, y1, color, radius: 0.0 });
        if header {
            rect(0.0, 0.0, table.width, down, colors.surface);
        }
        rect(0.0, 0.0, table.width, stroke, colors.border);
        if last {
            rect(0.0, grid - stroke, table.width, grid, colors.border);
        }
        rect(0.0, 0.0, stroke, down, colors.border);
        for &edge in &edges {
            rect(edge - stroke, 0.0, edge, down, colors.border);
        }
        LineBox {
            layout: self.label("", size, colors.text, false),
            x: table.x,
            top,
            height,
            under,
            check: None,
            active: false,
            row: Some(Row { first: table.first, cells, edges, width: table.width, shown: table.shown, bar }),
        }
    }

    /// How far the table of a row is moved.
    fn slide(&self, boxed: &LineBox) -> f32 {
        boxed.row.as_ref().map_or(0.0, |row| self.slides.get(&row.first).map_or(0.0, |slide| slide.clamp(0.0, (row.width - row.shown).max(0.0))))
    }

    fn ensure(&mut self, line: usize) -> Rc<LineBox> {
        if let Some(found) = &self.cache[line]
            && found.active == self.is_active(line)
        {
            return found.clone();
        }
        let built = Rc::new(self.build(line));
        self.heights.set(line, built.height);
        self.cache[line] = Some(built.clone());
        built
    }

    /// Lays out line `line` with the look of its kind.
    fn build(&mut self, line: usize) -> LineBox {
        let text = self.line_text(line).to_owned();
        let kind = self.kind(line);
        let active = self.is_active(line);
        let markup_view = self.look == Look::Markdown && self.view == View::Markup;
        if let Kind::Row { header } = kind
            && !active
            && !markup_view
        {
            return self.build_row(line, &text, header);
        }
        let colors = self.style.colors.clone();
        let size = self.base_size();
        let unit = self.unit_px();
        let width = self.column_width();
        let prose = format!("\"{}\", sans-serif", self.style.family);
        let mono = self.mono_look() || matches!(kind, Kind::Code | Kind::Fence);
        let pale = pale(&colors);

        // What the line's pieces look like.
        let mut runs = Runs::new();
        let mut font_size = if matches!(kind, Kind::Code | Kind::Fence) && !self.mono_look() { size * 0.92 } else { size };
        let mut color = colors.text;
        let mut weight = None;
        let mut x = 0.0f32;
        let mut top = 0.0f32;
        let mut bottom = 0.0f32;
        let mut min_height = 0.0f32;
        let mut under = Vec::new();
        let mut check = None;
        let mut boxes: Vec<InlineBox> = Vec::new();
        let wrap = self.style.wrap;
        let mut hanging: Option<usize> = None;
        let mut inline_from = None;
        let line_height = if mono { 1.45 } else { 1.55 };
        let shown_markup = active || markup_view;
        let quote_step = size * 1.1;
        let item_step = size * 1.5;

        match kind {
            Kind::Code if self.look != Look::Markdown => {
                if let Some(spans) = self.colors.get(line).cloned().flatten() {
                    for (range, c) in spans.iter() {
                        if range.end <= text.len() {
                            runs.push((range.clone(), StyleProperty::Brush(*c)));
                        }
                    }
                }
            }
            Kind::Blank | Kind::Text => inline_from = Some(0),
            Kind::Heading { level, prefix } => {
                let scale = [1.7, 1.4, 1.2, 1.08, 1.0, 1.0][(level as usize).clamp(1, 6) - 1];
                if !markup_view {
                    font_size = size * scale;
                    if line > 0 {
                        top = size * if level <= 2 { 0.7 } else { 0.45 };
                    }
                }
                weight = Some(if level <= 3 { FontWeight::BOLD } else { FontWeight::SEMI_BOLD });
                color = colors.accent;
                // The hashes look like the heading they make and start where every line does.
                if !shown_markup {
                    hide(0..prefix as usize, &mut runs);
                }
                inline_from = Some(prefix as usize);
            }
            Kind::Item { indent, marker, ordered, task, depth } if !markup_view => {
                let (indent, content) = (indent as usize, (indent + marker) as usize);
                x = depth as f32 * item_step + item_step;
                // A little air between the items.
                top = size * 0.15;
                bottom = top;
                hide(0..indent, &mut runs);
                let middle = top + size * line_height / 2.0;
                if let Some(checked) = task {
                    hide(indent..content, &mut runs);
                    let side = (size * 1.15).round();
                    let (x0, y0) = (x - item_step + (item_step - side) / 2.0 - size * 0.15, middle - side / 2.0);
                    under.push(Draw::Task { x: x0, y: y0, side, checked });
                    if checked {
                        color = colors.muted;
                        runs.push((content..text.len(), StyleProperty::Strikethrough(true)));
                    }
                    check = Some((x0 - unit, y0 - unit, x0 + side + unit, y0 + side + unit));
                } else if ordered {
                    // The number is a part of the text; the text after it starts at one place however many spaces are
                    // between them.
                    let sign = indent + text[indent..content].trim_end().len();
                    runs.push((indent..sign, StyleProperty::Brush(colors.accent)));
                    hide(sign..content, &mut runs);
                    boxes.push(InlineBox {
                        id: 900,
                        kind: InlineBoxKind::InFlow,
                        index: sign,
                        width: size * 0.4,
                        height: 0.0,
                        baseline: None,
                        vertical_align: VerticalAlign::BASELINE,
                    });
                    hanging = Some(content);
                } else {
                    hide(indent..content, &mut runs);
                    // A dot, a ring, a square: drawn, the signs of the fonts are too small.
                    let (cx, cy) = (x - item_step / 2.0 - size * 0.1, middle);
                    let radius = size * 0.2;
                    let color = colors.accent;
                    under.push(match depth % 3 {
                        0 => Draw::Rect { x0: cx - radius, y0: cy - radius, x1: cx + radius, y1: cy + radius, color, radius },
                        1 => Draw::Ring { cx, cy, radius, stroke: (size * 0.09).max(1.0), color },
                        _ => {
                            let half = size * 0.17;
                            Draw::Rect { x0: cx - half, y0: cy - half, x1: cx + half, y1: cy + half, color, radius: size * 0.04 }
                        }
                    });
                }
                inline_from = Some(content);
            }
            Kind::More { indent, depth } if !markup_view => {
                x = depth as f32 * item_step + item_step;
                hide(0..indent as usize, &mut runs);
                inline_from = Some(indent as usize);
            }
            Kind::Quote { prefix, depth } if !markup_view => {
                x = depth as f32 * quote_step;
                hide(0..prefix as usize, &mut runs);
                color = colors.muted;
                for level in 0..depth {
                    let bx = level as f32 * quote_step + size * 0.2;
                    under.push(Draw::Rect { x0: bx, y0: 0.0, x1: bx + (unit * 0.75).max(2.0), y1: BOTTOM + 1.0, color: colors.border, radius: 0.0 });
                }
                inline_from = Some(prefix as usize);
            }
            Kind::Fence | Kind::Code if !markup_view => {
                let block = self.outline.lines[line].block;
                let fence = kind == Kind::Fence;
                let first = line == 0 || self.outline.lines[line - 1].block != block;
                let last = line + 1 >= self.starts.len() || self.outline.lines[line + 1].block != block;
                if fence && !active {
                    hide(0..text.len(), &mut runs);
                } else if fence {
                    runs.push((0..text.len(), StyleProperty::Brush(pale)));
                } else {
                    let mut start = line;
                    while start > 0 && self.outline.lines[start - 1].block == block && self.outline.lines[start - 1].kind == Kind::Code {
                        start -= 1;
                    }
                    if let Some(colored) = self.block_colors(block, start)
                        && let Some(Some(spans)) = colored.get(line - start)
                    {
                        for (range, c) in spans {
                            if range.end <= text.len() {
                                runs.push((range.clone(), StyleProperty::Brush(*c)));
                            }
                        }
                    }
                }
                x = size * 0.9;
                let shown_first = first || (line > 0 && !active && self.outline.lines[line - 1].kind == Kind::Fence && self.outline.lines[line - 1].block == block && line >= 1 && {
                    let before = line - 1;
                    before == 0 || self.outline.lines[before - 1].block != block
                });
                let shown_last = last || (!active && line + 1 < self.starts.len() && self.outline.lines[line + 1].kind == Kind::Fence && {
                    let after = line + 1;
                    after + 1 >= self.starts.len() || self.outline.lines[after + 1].block != block
                });
                if !(fence && !active) {
                    if shown_first {
                        top = size * 0.5;
                    }
                    if shown_last {
                        bottom = size * 0.5;
                    }
                    // One panel over the lines of the block: rounded at its top and bottom, the lines meeting
                    // without a seam between them.
                    let radius = size * 0.35;
                    let y1 = if shown_last { BOTTOM } else { BOTTOM + 1.0 };
                    if shown_first || shown_last {
                        under.push(Draw::Rect { x0: 0.0, y0: 0.0, x1: width, y1, color: colors.surface, radius });
                        if !shown_first {
                            under.push(Draw::Rect { x0: 0.0, y0: 0.0, x1: width, y1: radius * 2.0, color: colors.surface, radius: 0.0 });
                        }
                        if !shown_last {
                            under.push(Draw::Rect { x0: 0.0, y0: BOTTOM - radius * 2.0, x1: width, y1, color: colors.surface, radius: 0.0 });
                        }
                    } else {
                        under.push(Draw::Rect { x0: 0.0, y0: 0.0, x1: width, y1, color: colors.surface, radius: 0.0 });
                    }
                }
            }
            Kind::Row { .. } => {
                for at in text.match_indices('|').map(|(at, _)| at) {
                    runs.push((at..at + 1, StyleProperty::Brush(pale)));
                }
                inline_from = Some(0);
            }
            Kind::Rule => {
                if active || markup_view {
                    runs.push((0..text.len(), StyleProperty::Brush(pale)));
                } else {
                    hide(0..text.len(), &mut runs);
                    // A line is never lower than its default font: without this the header stands apart from the rows.
                    font_size = HIDDEN;
                }
            }
            Kind::Divider => {
                if active || markup_view {
                    runs.push((0..text.len(), StyleProperty::Brush(pale)));
                } else {
                    hide(0..text.len(), &mut runs);
                    min_height = size * line_height;
                    let y = min_height / 2.0;
                    under.push(Draw::Rect { x0: 0.0, y0: y - 1.0, x1: width, y1: y + (unit * 0.25).max(1.0), color: colors.border, radius: 1.0 });
                }
            }
            _ => {
                inline_from = Some(model::content_start(kind));
            }
        }

        if self.look == Look::Markdown
            && let Some(from) = inline_from
        {
            style_inline(&text, from, font_size, &colors, shown_markup, &mut runs);
        }

        // Tabs go to the next stop of four columns.
        if text.contains('\t') {
            let char_width = if mono { self.mono_width * font_size / size.max(1.0) } else { font_size * 0.55 };
            let mut column = 0usize;
            for (at, c) in text.char_indices() {
                if c == '\t' {
                    let spaces = TAB - column % TAB;
                    runs.push((at..at + 1, StyleProperty::FontSize(HIDDEN)));
                    boxes.push(InlineBox {
                        id: 1000 + at as u64,
                        kind: InlineBoxKind::InFlow,
                        index: at,
                        width: spaces as f32 * char_width,
                        height: 0.0,
                        baseline: None,
                        vertical_align: VerticalAlign::BASELINE,
                    });
                    column += spaces;
                } else {
                    column += 1;
                }
            }
        }

        let family = if mono { MONO.to_owned() } else { prose };
        let mut builder = self.layouts.ranged_builder(&mut self.fonts, &text, 1.0, true);
        builder.push_default(StyleProperty::FontFamily(FontFamily::Source(family.into())));
        builder.push_default(StyleProperty::FontSize(font_size));
        builder.push_default(StyleProperty::Brush(color));
        builder.push_default(StyleProperty::LineHeight(LineHeight::FontSizeRelative(line_height)));
        builder.push_default(StyleProperty::UnderlineBrush(Some(colors.accent)));
        // A long address or path goes on in the next line instead of out of the window.
        builder.push_default(StyleProperty::OverflowWrap(OverflowWrap::BreakWord));
        if let Some(weight) = weight {
            builder.push_default(StyleProperty::FontWeight(weight));
        }
        for (range, property) in runs {
            if range.start < range.end && range.end <= text.len() {
                builder.push(property, range);
            }
        }
        for inline_box in boxes {
            builder.push_inline_box(inline_box);
        }
        let mut layout: Layout<Color> = builder.build(&text);
        let available = (width - x).max(size * 4.0);
        let max = if wrap { Some(available) } else { None };
        layout.break_all_lines(max);
        // The number of an item goes left of its text, and the wrapped lines of the text start under it.
        if let Some(content) = hanging {
            let indent = Cursor::from_byte_index(&layout, content, Affinity::Downstream).geometry(&layout, 0.0).x0 as f32;
            let room = (self.column_left() + x).max(0.0);
            let outdent = indent.min(room);
            if indent > 0.0 {
                x -= outdent;
                layout.set_text_indent(indent, IndentOptions { each_line: false, hanging: true });
                layout.break_all_lines(max.map(|max| max + outdent));
            }
        }
        layout.align(Alignment::Start, AlignmentOptions::default());
        let text_height = layout.height();
        let height = (text_height + top + bottom).max(min_height);
        if min_height > text_height + top + bottom {
            top += (min_height - text_height - top - bottom) / 2.0;
        }
        // Rectangles counted from the line's bottom.
        for draw in &mut under {
            if let Draw::Rect { y0, y1, .. } = draw {
                for y in [y0, y1] {
                    if *y >= BOTTOM / 2.0 {
                        *y = *y - BOTTOM + height;
                    }
                }
            }
        }
        LineBox { layout, x, top, height, under, check, active, row: None }
    }

    /// A short piece of text drawn beside a line: a bullet, a number.
    fn label(&mut self, text: &str, size: f32, color: Color, mono: bool) -> Layout<Color> {
        let family = if mono { MONO.to_owned() } else { format!("\"{}\", sans-serif", self.style.family) };
        let mut builder = self.layouts.ranged_builder(&mut self.fonts, text, 1.0, true);
        builder.push_default(StyleProperty::FontFamily(FontFamily::Source(family.into())));
        builder.push_default(StyleProperty::FontSize(size));
        builder.push_default(StyleProperty::Brush(color));
        builder.push_default(StyleProperty::LineHeight(LineHeight::FontSizeRelative(1.2)));
        let mut layout: Layout<Color> = builder.build(text);
        layout.break_all_lines(None);
        layout.align(Alignment::Start, AlignmentOptions::default());
        layout
    }

    fn number(&mut self, line: usize) -> Rc<Layout<Color>> {
        if let Some(found) = self.numbers.get(&line) {
            return found.clone();
        }
        let size = self.base_size();
        let color = self.style.colors.muted;
        let label = Rc::new(self.label(&(line + 1).to_string(), size, color, true));
        if self.numbers.len() > 4000 {
            self.numbers.clear();
        }
        self.numbers.insert(line, label.clone());
        label
    }

    // ---- Places ----

    /// The cursor's box in document pixels: x, top, bottom.
    fn caret_box(&mut self, at: usize) -> (f32, f64, f64) {
        let line = self.line_of(at);
        let boxed = self.ensure(line);
        let (x, y0, _, y1) = boxed.caret(at - self.starts[line], self.slide(&boxed));
        let top = self.heights.before(line);
        let x = self.column_left() + x;
        if y1 - y0 < 2.0 {
            let top = top + boxed.top as f64;
            return (x, top, top + self.line_height(self.mono_look()) as f64);
        }
        (x, top + y0 as f64, top + y1 as f64)
    }

    /// The place under a point of the document (pixels, the horizontal scroll left out).
    fn place_at(&mut self, x: f32, y: f64) -> usize {
        if y < 0.0 {
            return 0;
        }
        if y >= self.heights.total() {
            return self.text.len();
        }
        let line = self.heights.find(y);
        let boxed = self.ensure(line);
        let line = self.heights.find(y);
        let boxed = if self.cache[line].is_some() { self.ensure(line) } else { boxed };
        let at = boxed.hit(x - self.column_left(), (y - self.heights.before(line)) as f32, self.slide(&boxed));
        self.settle(self.starts[line] + at.min(self.line_end(line) - self.starts[line]))
    }

    fn previous_char(&self, at: usize) -> usize {
        self.text[..at].char_indices().next_back().map_or(0, |(i, _)| i)
    }

    fn next_char(&self, at: usize) -> usize {
        self.text[at..].chars().next().map_or(at, |c| at + c.len_utf8())
    }

    fn previous_word(&self, at: usize) -> usize {
        let before = &self.text[..at];
        let mut chars = before.char_indices().rev().peekable();
        while let Some(&(_, c)) = chars.peek() {
            if c == '\n' || !c.is_whitespace() {
                break;
            }
            chars.next();
        }
        let Some(&(i, first)) = chars.peek() else { return 0 };
        if first == '\n' {
            return i;
        }
        let word = is_word_char(first);
        let mut position = i;
        for (i, c) in chars {
            if c == '\n' || c.is_whitespace() || is_word_char(c) != word {
                break;
            }
            position = i;
        }
        position
    }

    fn next_word(&self, at: usize) -> usize {
        let after = &self.text[at..];
        let mut chars = after.char_indices().peekable();
        let Some(&(_, first)) = chars.peek() else { return at };
        if first == '\n' {
            return at + 1;
        }
        let mut end = at;
        if !first.is_whitespace() {
            let word = is_word_char(first);
            while let Some(&(i, c)) = chars.peek() {
                if c.is_whitespace() || is_word_char(c) != word {
                    break;
                }
                end = at + i + c.len_utf8();
                chars.next();
            }
        }
        while let Some(&(i, c)) = chars.peek() {
            if c == '\n' || !c.is_whitespace() {
                break;
            }
            end = at + i + c.len_utf8();
            chars.next();
        }
        end.max(self.next_char(at).min(self.text.len()))
    }

    fn word_around(&self, at: usize) -> (usize, usize) {
        let class = |c: char| if is_word_char(c) { 0 } else if c.is_whitespace() { 1 } else { 2 };
        let line = self.line_of(at);
        let (start, end) = (self.starts[line], self.line_end(line));
        let Some(c) = self.text[at..end].chars().next().or_else(|| self.text[start..at].chars().next_back()) else { return (at, at) };
        let kind = class(c);
        let mut a = at;
        for (i, c) in self.text[start..at].char_indices().rev() {
            if class(c) != kind {
                break;
            }
            a = start + i;
        }
        let mut b = at;
        for (i, c) in self.text[at..end].char_indices() {
            if class(c) != kind {
                break;
            }
            b = at + i + c.len_utf8();
        }
        (a, b)
    }

    /// Home: the start of the text of the line (after its indent or markup), then its very start.
    fn home(&self, at: usize) -> usize {
        let line = self.line_of(at);
        let start = self.starts[line];
        let first = start + self.hidden_head(line);
        let text = self.line_text(line);
        let content = match self.look {
            Look::Markdown if self.view != View::Markup => model::content_start(self.kind(line)),
            _ => indent::leading(text).len(),
        }
        .min(text.len());
        let content = (start + content).max(first);
        if at == content { first } else { content }
    }

    // ---- Editing ----

    fn editable(&self) -> bool {
        !self.readonly && !(self.look == Look::Markdown && self.view == View::Read)
    }

    /// Replaces `range` with `with`, keeps the lines, caches and heights in step. No history here.
    fn splice(&mut self, range: Range<usize>, with: &str) {
        let first = self.line_of(range.start);
        let last = self.line_of(range.end);
        let old_end = self.line_end(last);
        self.quiet = false;
        self.held = None;
        self.paragraphs = None;
        self.text.replace_range(range.clone(), with);
        let delta = with.len() as isize - (range.end - range.start) as isize;
        let new_end = (old_end as isize + delta) as usize;
        let base = self.starts[first];
        let fresh: Vec<usize> = std::iter::once(base).chain(self.text[base..new_end].match_indices('\n').map(|(i, _)| base + i + 1)).collect();
        let added = fresh.len();
        let tail: Vec<usize> = self.starts[last + 1..].iter().map(|&s| (s as isize + delta) as usize).collect();
        self.starts.truncate(first);
        self.starts.extend(fresh);
        self.starts.extend(tail);
        let removed = last - first + 1;
        if added != removed {
            // The tables below keep how far they are moved.
            self.slides = self.slides.drain().map(|(line, slide)| (if line > last { line + added - removed } else { line }, slide)).collect();
        }
        self.cache.splice(first..first + removed, std::iter::repeat_n(None, added));
        self.colors.splice(first..first + removed, std::iter::repeat_n(None, added));
        let estimates: Vec<f32> = (first..first + added).map(|i| self.estimate(i)).collect();
        self.heights.values.splice(first..first + removed, estimates);
        self.heights.rebuild();
        self.numbers.clear();
        if self.look == Look::Markdown {
            let old = std::mem::take(&mut self.outline);
            let mut old_lines = old.lines;
            old_lines.splice(first..first + removed, std::iter::repeat_n(model::Line { kind: Kind::Blank, block: u32::MAX }, added));
            self.outline = model::outline((0..self.starts.len()).map(|i| self.line_text(i)));
            self.tables.clear();
            let edited_blocks: Vec<u32> = self.outline.lines[first..first + added].iter().map(|l| l.block).collect();
            for (index, (old, new)) in old_lines.iter().zip(&self.outline.lines).enumerate() {
                let near = |l: &model::Line| matches!(l.kind, Kind::Row { .. } | Kind::Rule | Kind::Code | Kind::Fence);
                if old.kind != new.kind || (near(new) && edited_blocks.contains(&new.block)) {
                    self.cache[index] = None;
                }
            }
            // Block numbers after the edit moved: what is active is found again.
            self.active = self.block_at(self.focus.min(self.text.len()));
            for block in edited_blocks {
                self.invalidate_block(block);
            }
        }
        self.pending.push((range, with.to_owned()));
    }

    /// Applies changes (in order) as one step of history, then puts the selection at `after`.
    fn apply(&mut self, changes: Vec<(Range<usize>, String)>, after: (usize, usize), typing: bool) {
        let before = (self.anchor, self.focus);
        let (_, row, _) = self.caret_box(self.focus);
        let mut done = Vec::new();
        for (range, with) in changes {
            let removed = self.text[range.clone()].to_owned();
            self.splice(range.clone(), &with);
            done.push(Change { at: range.start, removed, inserted: with });
        }
        self.history.redo.clear();
        let now = Instant::now();
        let merged = typing
            && done.len() == 1
            && self.history.undo.last().is_some_and(|last| {
                last.typing && last.when.is_some_and(|when| now.duration_since(when) < Duration::from_secs(1)) && last.changes.len() == 1 && {
                    let previous = &last.changes[0];
                    previous.removed.is_empty() && done[0].removed.is_empty() && previous.at + previous.inserted.len() == done[0].at && !done[0].inserted.contains(['\n', ' '])
                }
            });
        if merged {
            let last = self.history.undo.last_mut().unwrap();
            last.changes[0].inserted.push_str(&done[0].inserted);
            last.after = after;
            last.when = Some(now);
        } else {
            let undo = &mut self.history.undo;
            undo.push(Step { changes: done, before, after, typing, when: Some(now) });
            if undo.len() > 500 {
                undo.remove(0);
            }
        }
        self.anchor = self.clamp(after.0);
        self.focus = self.clamp(after.1);
        self.goal = None;
        self.reveal = true;
        self.activate();
        let (_, now, _) = self.caret_box(self.focus);
        self.clear = (false, now > row + self.base_size() as f64 * 0.5);
    }

    fn undo(&mut self) -> bool {
        let Some(step) = self.history.undo.pop() else { return false };
        for change in step.changes.iter().rev() {
            self.splice(change.at..change.at + change.inserted.len(), &change.removed);
        }
        self.anchor = self.clamp(step.before.0);
        self.focus = self.clamp(step.before.1);
        // A task ticked far from the cursor: there is no reason to go to the cursor.
        self.reveal = step.before != step.after;
        self.clear = (true, true);
        self.history.redo.push(step);
        self.activate();
        true
    }

    fn redo(&mut self) -> bool {
        let Some(step) = self.history.redo.pop() else { return false };
        for change in &step.changes {
            self.splice(change.at..change.at + change.removed.len(), &change.inserted);
        }
        self.anchor = self.clamp(step.after.0);
        self.focus = self.clamp(step.after.1);
        self.reveal = step.before != step.after;
        self.clear = (true, true);
        self.history.undo.push(step);
        self.activate();
        true
    }

    /// What typing does by itself at this place: a mark of a list, a heading or a quote gets its space at once, two
    /// hyphens become a dash. `last`: what came out so just before. `true`: the letter is taken.
    fn shorthand(&mut self, typed: &str, last: Option<&Shorthand>) -> bool {
        let at = self.focus;
        let mut letters = typed.chars();
        let (Some(c), None) = (letters.next(), letters.next()) else { return false };
        let line = self.line_of(at);
        if self.anchor != at || self.look == Look::Code || self.look == Look::Markdown && matches!(self.kind(line), Kind::Code | Kind::Fence) {
            return false;
        }
        let start = self.starts[line];
        let before = self.text[start..at].to_owned();
        let lead = before.trim_start_matches([' ', '\t']);
        let (mut range, mut with, mut result) = (at..at, String::new(), None);
        if self.look == Look::Markdown && self.view == View::Edit {
            let digits = |text: &str| !text.is_empty() && text.len() <= 9 && text.bytes().all(|b| b.is_ascii_digit());
            let spaced = last.is_some_and(|last| last.typed.is_empty() && last.range.end == at) && before.ends_with(' ');
            let mark = lead.trim_end();
            if spaced {
                // The space is there already: the one typed out of habit is it.
                if c == ' ' {
                    return true;
                }
                range = at - 1..at;
                let hashes = mark.bytes().all(|b| b == b'#');
                if c == '#' && hashes && mark.len() < 6 || c == '>' && mark.ends_with('>') {
                    with = format!("{c} ");
                    result = Some(String::new());
                } else if c == '#' && hashes || c == '-' && mark == "-" || c == '+' && mark == "+" || c.is_ascii_digit() && (mark == "+" || mark.ends_with(['.', ')'])) {
                    with = c.into();
                }
            } else {
                let begins = match c {
                    '-' | '+' => lead.is_empty(),
                    '#' | '>' => lead.is_empty() && before.len() <= 3,
                    '.' | ')' => digits(lead),
                    ']' => model::item(&format!("{before}]")).is_some_and(|(indent, marker, _, task)| task.is_some() && indent + marker == before.len() + 1),
                    _ => false,
                };
                if begins && !self.text[at..].starts_with([' ', '\t']) {
                    with = format!("{c} ");
                    result = Some(String::new());
                }
            }
        }
        if with.is_empty() && self.dashes {
            // A line of hyphens alone may become a line across the page or a part of a table: the dash waits for
            // another letter.
            let only = before.chars().all(|c| matches!(c, '-' | '|' | ':' | ' ' | '\t'));
            if c == '-' && !only && before.ends_with('-') && !before.ends_with("--") && self.dash_fits(&before) {
                range = at - 1..at;
                with = "—".into();
                result = Some("--".into());
            } else if c != '-' && !matches!(c, '|' | ':') && lead == "--" {
                range = at - 2..at;
                with = format!("—{c}");
                result = Some(format!("--{c}"));
            }
        }
        if with.is_empty() {
            return false;
        }
        let caret = range.start + with.len();
        let typing = range.is_empty();
        let made = match &result {
            Some(typed) if typed.is_empty() => caret - 1..caret,
            _ => range.start..caret,
        };
        self.apply(vec![(range, with)], (caret, caret), typing);
        self.shorthand = result.map(|typed| Shorthand { range: made, typed });
        true
    }

    /// Two hyphens here are a dash, not a piece of code, of an address or of a comment.
    fn dash_fits(&self, before: &str) -> bool {
        let word = before.rsplit(char::is_whitespace).next().unwrap_or_default();
        !(before.contains("<!-") || word.contains("://") || word.contains("](") || word.starts_with("www."))
            && (self.look != Look::Markdown || before.matches('`').count().is_multiple_of(2))
    }

    /// Types `text` over the selection.
    fn insert(&mut self, text: &str, typing: bool) {
        let (a, b) = self.ordered();
        let mut range = a..b;
        let mut with = text.to_owned();
        // A closing bracket at the start of a line of code goes back one step.
        if a == b && self.code_here(a) && matches!(text, "}" | ")" | "]") {
            let line = self.line_of(a);
            let before = &self.text[self.starts[line]..a];
            if let Some(remove) = indent::dedent_for_close(before, &self.unit) {
                range = a - remove..a;
                with = text.to_owned();
            }
        }
        let after = range.start + with.len();
        self.apply(vec![(range, with)], (after, after), typing);
    }

    /// Is `at` in code: a code file, or a code block of Markdown.
    fn code_here(&self, at: usize) -> bool {
        match self.look {
            Look::Code => true,
            Look::Markdown => matches!(self.kind(self.line_of(at)), Kind::Code),
            Look::Plain => false,
        }
    }

    fn colon_opens(&self) -> bool {
        matches!(self.highlight, Some("py" | "yaml" | "yml" | "nim" | "coffee"))
    }

    fn enter(&mut self) {
        let (a, b) = self.ordered();
        let line = self.line_of(a);
        let start = self.starts[line];
        let before = self.text[start..a].to_owned();
        let after = self.text[b..self.line_end(self.line_of(b))].to_owned();
        if self.code_here(a) {
            let (lead, tail) = indent::code_enter(&before, &after, &self.unit, self.colon_opens() || self.look == Look::Markdown && before.trim_end().ends_with(':'));
            let inserted = format!("\n{lead}{tail}");
            let caret = a + 1 + lead.len();
            self.apply(vec![(a..b, inserted)], (caret, caret), false);
            return;
        }
        if self.look == Look::Markdown {
            // Before the first letter of an item: an empty item above, the text goes on in one of its own.
            let begins = !after.trim().is_empty() && indent::list_enter(&before).is_none();
            match if begins { indent::list_enter(&format!("{before}x")) } else { indent::list_enter(&before) } {
                None if after.trim().is_empty() => {
                    // Enter on an empty item ends the list.
                    let lead = indent::leading(&before).len();
                    self.apply(vec![(start + lead..b, String::new())], (start + lead, start + lead), false);
                }
                carried => {
                    let carried = carried.unwrap_or_default();
                    let caret = a + 1 + carried.len();
                    self.apply(vec![(a..b, format!("\n{carried}"))], (caret, caret), false);
                }
            }
            return;
        }
        let lead = if self.look == Look::Plain { String::new() } else { indent::leading(&before).to_owned() };
        let caret = a + 1 + lead.len();
        self.apply(vec![(a..b, format!("\n{lead}"))], (caret, caret), false);
    }

    fn backspace(&mut self, word: bool) {
        let (a, b) = self.ordered();
        if a != b {
            self.apply(vec![(a..b, String::new())], (a, a), false);
            return;
        }
        if a == 0 {
            return;
        }
        let line = self.line_of(a);
        let start = self.starts[line];
        // At the start of a line that goes on an item its indent is not seen: the line joins the one above.
        if line > 0 && matches!(self.kind(line), Kind::More { .. }) && a == start + self.hidden_head(line) && self.hidden_head(line) > 0 {
            self.apply(vec![(start - 1..a, String::new())], (start - 1, start - 1), false);
            return;
        }
        // At the start of an item's text: the mark goes, the text stays.
        if self.look == Look::Markdown && self.view == View::Edit {
            let kind = self.kind(line);
            let content = model::content_start(kind);
            if content > 0 && a == start + content && matches!(kind, Kind::Item { .. } | Kind::Quote { .. } | Kind::Heading { .. }) {
                let keep = match kind {
                    Kind::Item { indent, .. } => indent as usize,
                    _ => 0,
                };
                self.apply(vec![(start + keep..a, String::new())], (start + keep, start + keep), false);
                return;
            }
        }
        let before = &self.text[start..a];
        let from = if word {
            self.previous_word(a)
        } else if self.code_here(a) && !before.is_empty() && before.bytes().all(|b| b == b' ') && self.unit != "\t" {
            let step = self.unit.len();
            let remove = match before.len() % step {
                0 => step,
                rest => rest,
            };
            a - remove.min(before.len())
        } else {
            self.previous_char(a)
        };
        self.apply(vec![(from..a, String::new())], (from, from), false);
    }

    fn delete(&mut self, word: bool) {
        let (a, b) = self.ordered();
        if a != b {
            self.apply(vec![(a..b, String::new())], (a, a), false);
            return;
        }
        if a >= self.text.len() {
            return;
        }
        let mut to = if word { self.next_word(a) } else { self.next_char(a) };
        // The next line joins this one: without its mark, which is not text.
        if self.text[a..to].ends_with('\n') {
            to += self.hidden_head(self.line_of(to));
        }
        self.apply(vec![(a..to, String::new())], (a, a), false);
    }

    /// Tab, Shift+Tab: one step of indent on every selected line (or the line of an item); a plain Tab inside a
    /// line types the indent.
    fn tab(&mut self, back: bool) {
        let (a, b) = self.ordered();
        let first = self.line_of(a);
        let last = self.line_of(b.max(a)).max(first);
        let last = if b > a && b == self.starts[last] && last > first { last - 1 } else { last };
        let in_item = self.look == Look::Markdown && matches!(self.kind(first), Kind::Item { .. });
        if !back && first == last && !in_item {
            let unit = self.unit.clone();
            self.insert(&unit, false);
            return;
        }
        let unit = self.unit.clone();
        let mut changes = Vec::new();
        let mut shift_a: isize = 0;
        let mut shift_b: isize = 0;
        let mut offset: isize = 0;
        for line in first..=last {
            let start = (self.starts[line] as isize + offset) as usize;
            if back {
                let text = self.line_text(line);
                let lead = indent::leading(text);
                let remove = if lead.starts_with('\t') { 1 } else { lead.len().min(unit.len().max(1)) };
                if remove == 0 {
                    continue;
                }
                changes.push((start..start + remove, String::new()));
                if line == first {
                    shift_a -= remove.min(a - self.starts[line]) as isize;
                }
                shift_b -= remove as isize;
                offset -= remove as isize;
            } else {
                if self.line_text(line).is_empty() && first != last {
                    continue;
                }
                changes.push((start..start, unit.clone()));
                if line == first {
                    shift_a += unit.len() as isize;
                }
                shift_b += unit.len() as isize;
                offset += unit.len() as isize;
            }
        }
        if changes.is_empty() {
            return;
        }
        let new_a = (a as isize + shift_a).max(0) as usize;
        let new_b = (b as isize + shift_b).max(new_a as isize) as usize;
        let after = if self.anchor <= self.focus { (new_a, new_b) } else { (new_b, new_a) };
        self.apply(changes, after, false);
    }

    fn toggle_task(&mut self, line: usize) {
        let Kind::Item { indent, task: Some(checked), .. } = self.kind(line) else { return };
        let text = self.line_text(line);
        let Some(open) = text[indent as usize..].find('[').map(|i| self.starts[line] + indent as usize + i) else { return };
        let mark = if checked { " " } else { "x" };
        let keep = (self.anchor, self.focus);
        self.apply(vec![(open + 1..open + 2, mark.into())], keep, false);
        // The cursor may be far from here: the text stays where it is.
        self.reveal = false;
    }

    // ---- Keys and the mouse ----

    fn move_to(&mut self, at: usize, extend: bool) {
        self.quiet = false;
        let was = self.line_of(self.focus);
        self.focus = self.settle(self.clamp(at));
        if !extend {
            self.anchor = self.focus;
        }
        let line = self.line_of(self.focus);
        self.reveal = true;
        self.clear = (line < was, line > was);
        self.activate();
    }

    /// Up or down by `rows` rows, keeping the place across.
    fn vertical(&mut self, rows: f64, extend: bool) {
        let (x, y0, y1) = self.caret_box(self.focus);
        let goal = *self.goal.get_or_insert(x);
        let at = if rows.abs() <= 1.0 {
            self.next_row(goal, rows > 0.0)
        } else {
            let height = (y1 - y0).max(1.0);
            let target = if rows < 0.0 { y0 + rows * height + height * 0.5 } else { y1 + (rows - 1.0) * height + height * 0.5 };
            if target < 0.0 {
                0
            } else if target >= self.heights.total() {
                self.text.len()
            } else {
                self.place_at(goal, target)
            }
        };
        let keep = self.goal;
        self.move_to(at, extend);
        self.goal = keep;
        self.clear = (rows < 0.0, rows > 0.0);
    }

    /// The place one row under the cursor or over it: in the same line while it is wrapped, else in the next line. The
    /// room around the text of a line (items, headings) is no row.
    fn next_row(&mut self, x: f32, down: bool) -> usize {
        let across = x - self.column_left();
        let mut line = self.line_of(self.focus);
        let boxed = self.ensure(line);
        let slide = self.slide(&boxed);
        let at = self.focus - self.starts[line];
        let (_, y0, _, y1) = boxed.caret(at, slide);
        let text = boxed.part(at, slide).0.height();
        let y = if down { y1 + 1.0 } else { y0 - 1.0 };
        let inside = y1 - y0 >= 2.0 && if down { y < boxed.top + text - 0.5 } else { y > boxed.top };
        let found = if inside {
            boxed.hit(across, y, slide)
        } else {
            loop {
                if down && line + 1 >= self.starts.len() {
                    return self.text.len();
                }
                if !down && line == 0 {
                    return 0;
                }
                line = if down { line + 1 } else { line - 1 };
                let boxed = self.ensure(line);
                // The `|---|` of a table that isn't being edited has no height.
                if boxed.height >= 2.0 {
                    break boxed.hit(across, if down { boxed.top } else { boxed.top + boxed.height }, self.slide(&boxed));
                }
            }
        };
        self.starts[line] + found.min(self.line_end(line) - self.starts[line])
    }

    /// A key from the window. `text` is the key's text (Slint's special keys included).
    pub fn key(&mut self, text: &str, control: bool, shift: bool, alt: bool) -> Outcome {
        let mut out = Outcome { handled: true, edited: false };
        let editable = self.editable();
        let first = text.chars().next().unwrap_or('\0');
        let single = text.chars().count() == 1;
        let letter = |latin: char, cyrillic: char| single && (first.eq_ignore_ascii_case(&latin) || first.to_lowercase().eq(cyrillic.to_lowercase()));
        // Shift, Ctrl, Alt by themselves do nothing, and what was just typed is still what was just typed.
        if single && ('\u{10}'..='\u{18}').contains(&first) {
            return Outcome::default();
        }
        // A block in the hand: Esc puts it back, the other keys wait.
        match self.block_hold() {
            Hold::Carried => {
                if key_is(text, Key::Escape) {
                    self.held = None;
                }
                return out;
            }
            _ => self.held = None,
        }
        let undo_len = (self.history.undo.len(), self.history.redo.len());
        let text_len = self.text.len();
        let last = self.shorthand.take();
        if control && !alt {
            if letter('a', 'ф') {
                self.anchor = 0;
                self.focus = self.text.len();
                self.reveal = false;
                return out;
            }
            if letter('c', 'с') || key_is(text, Key::Insert) {
                let selected = self.selected_text().to_owned();
                if !selected.is_empty() {
                    clipboard::put(&selected);
                }
                return out;
            }
            if letter('x', 'ч') {
                let selected = self.selected_text().to_owned();
                if !selected.is_empty() && clipboard::put(&selected) && editable {
                    self.insert("", false);
                }
            } else if letter('v', 'м') {
                if editable && let Some(pasted) = clipboard::take() {
                    self.insert(&pasted, false);
                }
            } else if letter('z', 'я') {
                if editable {
                    if shift { self.redo() } else { self.undo() };
                }
            } else if letter('y', 'н') {
                if editable {
                    self.redo();
                }
            } else if key_is(text, Key::Home) {
                self.move_to(0, shift);
            } else if key_is(text, Key::End) {
                self.move_to(self.text.len(), shift);
            } else if key_is(text, Key::LeftArrow) {
                let at = self.over_head(self.previous_word(self.focus));
                self.move_to(at, shift);
            } else if key_is(text, Key::RightArrow) {
                let at = self.next_word(self.focus);
                self.move_to(at, shift);
            } else if key_is(text, Key::Backspace) {
                if editable {
                    self.backspace(true);
                }
            } else if key_is(text, Key::Delete) {
                if editable {
                    self.delete(true);
                }
            } else {
                out.handled = false;
            }
            out.edited = self.text.len() != text_len || (self.history.undo.len(), self.history.redo.len()) != undo_len;
            return out;
        }
        if shift && key_is(text, Key::Insert) {
            if editable && let Some(pasted) = clipboard::take() {
                self.insert(&pasted, false);
            }
        } else if shift && key_is(text, Key::Delete) && self.anchor != self.focus {
            let selected = self.selected_text().to_owned();
            if clipboard::put(&selected) && editable {
                self.insert("", false);
            }
        } else if key_is(text, Key::LeftArrow) {
            let (a, b) = self.ordered();
            let at = if a != b && !shift { a } else { self.over_head(self.previous_char(self.focus)) };
            self.goal = None;
            self.move_to(at, shift);
        } else if key_is(text, Key::RightArrow) {
            let (a, b) = self.ordered();
            let at = if a != b && !shift { b } else { self.next_char(self.focus) };
            self.goal = None;
            self.move_to(at, shift);
        } else if key_is(text, Key::UpArrow) {
            self.vertical(-1.0, shift);
        } else if key_is(text, Key::DownArrow) {
            self.vertical(1.0, shift);
        } else if key_is(text, Key::PageUp) || key_is(text, Key::PageDown) {
            let lines = (self.height as f64 / self.line_height(self.mono_look()) as f64).floor().max(1.0) - 1.0;
            let up = key_is(text, Key::PageUp);
            self.scroll = (self.scroll + if up { -1.0 } else { 1.0 } * self.height as f64 * 0.9).clamp(0.0, (self.heights.total() - self.height as f64).max(0.0));
            self.vertical(if up { -lines.max(1.0) } else { lines.max(1.0) }, shift);
        } else if key_is(text, Key::Home) {
            let at = self.home(self.focus);
            self.goal = None;
            self.move_to(at, shift);
        } else if key_is(text, Key::End) {
            let at = self.line_end(self.line_of(self.focus));
            self.goal = None;
            self.move_to(at, shift);
        } else if !editable {
            out.handled = false;
        } else if key_is(text, Key::Return) {
            self.enter();
        } else if key_is(text, Key::Backspace) {
            match last {
                Some(last) if self.anchor == self.focus && last.range.end == self.focus => {
                    let caret = last.range.start + last.typed.len();
                    self.apply(vec![(last.range, last.typed)], (caret, caret), false);
                }
                _ => self.backspace(false),
            }
        } else if key_is(text, Key::Delete) {
            self.delete(false);
        } else if key_is(text, Key::Tab) || key_is(text, Key::Backtab) {
            self.tab(shift || key_is(text, Key::Backtab));
        } else if !text.is_empty() && text.chars().all(|c| !c.is_control() && !('\u{F700}'..='\u{F8FF}').contains(&c)) && (!alt || control) {
            if !self.shorthand(text, last.as_ref()) {
                self.insert(text, true);
            }
        } else {
            out.handled = false;
        }
        out.edited = self.text.len() != text_len || (self.history.undo.len(), self.history.redo.len()) != undo_len;
        out
    }

    /// The mouse went down at (`x`, `y`) of the picture, logical pixels. `shift`: the selection goes up to there;
    /// `carry`: the block there is taken.
    pub fn press(&mut self, x: f32, y: f32, shift: bool, carry: bool) -> Outcome {
        let (px, py) = (x * self.style.scale, y * self.style.scale);
        let now = Instant::now();
        let (last, lx, ly, count) = self.clicks;
        let near = (lx - x).abs() < 4.0 && (ly - y).abs() < 4.0;
        let count = if near && now.duration_since(last) < Duration::from_millis(450) { count % 3 + 1 } else { 1 };
        self.clicks = (now, x, y, count);
        let doc_x = px + self.scroll_x;
        let doc_y = self.scroll + py as f64;
        self.pointer = (px, py);
        self.moved = false;
        self.shorthand = None;
        self.quiet = false;
        self.held = None;
        // The bar of a wide table: held, it follows the mouse; pressed beside, it comes there.
        if let Some((line, x, y)) = self.line_under(px, py) {
            let boxed = self.ensure(line);
            if let Some(row) = &boxed.row
                && let Some((x0, y0, x1, y1)) = row.bar
                && x >= x0
                && x <= x1
                && y >= y0 - self.unit_px() * 1.5
                && y <= y1 + self.unit_px() * 1.5
            {
                let scale = row.width / row.shown;
                let slide = self.slide(&boxed);
                let place = (x - x0) * scale;
                if place < slide || place > slide + row.shown {
                    self.slides.insert(row.first, (place - row.shown / 2.0).clamp(0.0, row.width - row.shown));
                }
                self.sliding = Some((row.first, scale));
                return Outcome { handled: true, edited: false };
            }
        }
        // A task's box.
        if count == 1 && !shift && !carry && self.look == Look::Markdown && self.view != View::Markup && self.editable() {
            let line = self.heights.find(doc_y);
            if doc_y < self.heights.total() {
                let boxed = self.ensure(line);
                if let Some((x0, y0, x1, y1)) = boxed.check {
                    let lx = doc_x - self.column_left();
                    let ly = (doc_y - self.heights.before(line)) as f32;
                    if lx >= x0 && lx <= x1 && ly >= y0 && ly <= y1 {
                        self.toggle_task(line);
                        return Outcome { handled: true, edited: true };
                    }
                }
            }
        }
        let at = self.place_at(doc_x, doc_y);
        if carry && let Some(lines) = self.block_under(px, py) {
            self.held = Some(Held { lines, pressed: Some(at), to: None });
            return Outcome { handled: true, edited: false };
        }
        match count {
            2 => {
                let (a, b) = self.word_around(at);
                self.anchor = a;
                self.focus = b;
            }
            3 => {
                let line = self.line_of(at);
                self.anchor = self.starts[line];
                self.focus = self.starts.get(line + 1).copied().unwrap_or(self.text.len());
            }
            _ => {
                self.focus = at;
                if !shift {
                    self.anchor = at;
                }
            }
        }
        self.goal = None;
        self.reveal = false;
        self.dragging = true;
        Outcome { handled: true, edited: false }
    }

    /// The line under a point of the picture (pixels), and the point in it: from the left of the text column, from the
    /// line's top.
    fn line_under(&mut self, px: f32, py: f32) -> Option<(usize, f32, f32)> {
        let y = self.scroll + py as f64;
        if y < self.heights.lead || y >= self.heights.total() {
            return None;
        }
        self.ensure(self.heights.find(y));
        let line = self.heights.find(y);
        Some((line, px + self.scroll_x - self.column_left(), (y - self.heights.before(line)) as f32))
    }

    /// The address under a point of the picture, logical pixels: of a link, or written as it is.
    pub fn link_at(&mut self, x: f32, y: f32) -> Option<String> {
        let (line, x, y) = self.line_under(x * self.style.scale, y * self.style.scale)?;
        let boxed = self.ensure(line);
        let slide = self.slide(&boxed);
        let at = boxed.hit(x, y, slide);
        let text = self.line_text(line);
        let (range, address) = match self.look {
            Look::Markdown if !matches!(self.kind(line), Kind::Code | Kind::Fence) => model::link(text, at),
            _ => None,
        }
        .or_else(|| model::address(text, at))?;
        // The place nearest to the point may be in a link the point is not on.
        boxed.areas(range, slide).iter().any(|&(x0, y0, x1, y1)| x >= x0 - 1.0 && x <= x1 + 1.0 && y >= y0 && y <= y1).then_some(address)
    }

    /// The mouse moved with the button down.
    pub fn drag(&mut self, x: f32, y: f32) {
        let (px, py) = (x * self.style.scale, y * self.style.scale);
        let (was, _) = self.pointer;
        self.moved |= (px - self.pointer.0).hypot(py - self.pointer.1) > self.style.scale * 3.0;
        if let Some((first, scale)) = self.sliding {
            self.pointer = (px, py);
            *self.slides.entry(first).or_insert(0.0) += (px - was) * scale;
            return;
        }
        if self.block_hold() == Hold::Carried {
            self.pointer = (px, py);
            self.aim();
            return;
        }
        if !self.dragging || !self.moved {
            return;
        }
        self.pointer = (px, py);
        self.select_to_pointer();
    }

    /// While the text is being selected or a block of it carried and the mouse is by the top or the bottom edge, the text
    /// goes on by itself, the faster the farther the mouse is; a selection sideways too when the lines are not wrapped.
    /// `true`: it moved.
    pub fn drag_on(&mut self, seconds: f32) -> bool {
        let carried = self.block_hold() == Hold::Carried;
        if !carried && (!self.dragging || !self.moved) {
            return false;
        }
        let (px, py) = self.pointer;
        let speed = |at: f32, size: f32, edge: f32| {
            let edge = edge.min(size / 4.0).max(1.0);
            let past = if at < edge { at - edge } else { (at - (size - edge)).max(0.0) };
            past.signum() * (past.abs() / edge).min(4.0).powf(1.5)
        };
        let step = self.line_height(self.mono_look()) * 26.0 * seconds.min(0.1);
        let most = (self.heights.total() + self.tail() as f64 - self.height as f64).max(0.0);
        let edge = self.unit_px() * 8.0;
        let foot = self.tail();
        let top = foot.max(self.heights.lead as f32);
        let down = if py < self.height / 2.0 { speed(py, self.height, top) } else { speed(py, self.height, foot) };
        let scroll = (self.scroll + (down * step) as f64).clamp(0.0, most.max(self.scroll));
        let mut across = self.scroll_x;
        if !self.style.wrap && !carried {
            let (caret, ..) = self.caret_box(self.focus);
            let right = speed(px, self.width, edge);
            // To the right only while the line goes on there.
            if right < 0.0 || caret - self.scroll_x > self.width - edge * 2.0 {
                across = (across + right * step).max(0.0);
            }
        }
        if scroll == self.scroll && across == self.scroll_x {
            return false;
        }
        self.scroll_to(scroll);
        self.scroll_x = across;
        if carried { self.aim() } else { self.select_to_pointer() }
        true
    }

    fn select_to_pointer(&mut self) {
        let (px, py) = self.pointer;
        let at = self.place_at(px + self.scroll_x, self.scroll + py as f64);
        let (_, _, _, count) = self.clicks;
        if count == 2 {
            let (a, b) = self.word_around(at);
            let (wa, wb) = self.word_around(self.anchor.min(self.focus));
            let _ = wb;
            if at < self.anchor { self.focus = a.min(wa) } else { self.focus = b };
        } else {
            self.focus = at;
        }
    }

    /// The button is let go; `put`: a block that is carried stays where it is shown, else it goes back.
    pub fn release(&mut self, put: bool) -> Outcome {
        self.sliding = None;
        if self.dragging {
            self.dragging = false;
            self.activate();
        }
        let hold = self.block_hold();
        let Some(Held { lines, pressed: Some(at), to }) = self.held.take_if(|held| held.pressed.is_some()) else { return Outcome::default() };
        match (hold, to) {
            (Hold::Carried, Some(to)) if put => {
                self.put_block(lines, to, at);
                Outcome { handled: true, edited: true }
            }
            (Hold::Carried, _) => Outcome::default(),
            _ => {
                self.focus = at;
                self.anchor = at;
                self.goal = None;
                self.reveal = false;
                self.activate();
                Outcome::default()
            }
        }
    }

    // ---- Carrying a block ----

    /// The mouse is at (`x`, `y`) of the picture, logical pixels, with Alt held; `None`: no longer. `true`: another
    /// block is to be shown.
    pub fn reach(&mut self, at: Option<(f32, f32)>) -> bool {
        if self.held.as_ref().is_some_and(|held| held.pressed.is_some()) {
            return false;
        }
        let lines = at.and_then(|(x, y)| self.block_under(x * self.style.scale, y * self.style.scale));
        let changed = self.held.as_ref().map(|held| &held.lines) != lines.as_ref();
        self.held = lines.map(|lines| Held { lines, pressed: None, to: None });
        changed
    }

    pub fn block_hold(&self) -> Hold {
        match &self.held {
            None => Hold::None,
            Some(held) if held.pressed.is_some() && self.moved => Hold::Carried,
            _ => Hold::Near,
        }
    }

    /// The lines of the text as blocks: Markdown as it is laid out, a plain text by its paragraphs.
    fn lines_of_blocks(&mut self) -> &[model::Line] {
        if self.look == Look::Markdown {
            return &self.outline.lines;
        }
        if self.paragraphs.is_none() {
            self.paragraphs = Some(blocks::paragraphs((0..self.starts.len()).map(|line| self.line_text(line))));
        }
        self.paragraphs.as_deref().unwrap_or_default()
    }

    /// The block under a point of the picture (pixels), when the text can be changed. Code has no blocks to carry.
    fn block_under(&mut self, px: f32, py: f32) -> Option<Range<usize>> {
        if !self.editable() || self.look == Look::Code {
            return None;
        }
        let (line, ..) = self.line_under(px, py)?;
        blocks::block(self.lines_of_blocks(), line)
    }

    /// Where the carried block would go now.
    fn aim(&mut self) {
        let Some(taken) = self.held.as_ref().map(|held| held.lines.clone()) else { return };
        let y = (self.scroll + self.pointer.1 as f64).clamp(self.heights.lead, (self.heights.total() - 1.0).max(self.heights.lead));
        self.ensure(self.heights.find(y));
        let line = self.heights.find(y);
        let over = blocks::unit(self.lines_of_blocks(), line);
        let lower = y > (self.heights.before(over.start) + self.heights.before(over.end)) / 2.0;
        let to = blocks::place(self.lines_of_blocks(), &taken, line, lower);
        if let Some(held) = &mut self.held {
            held.to = to;
        }
    }

    /// One step of the history; the cursor goes along, to the place `at` the block was taken by.
    fn put_block(&mut self, lines: Range<usize>, to: blocks::Place, at: usize) {
        let caret = at.clamp(self.starts[lines.start], self.line_end(lines.end - 1));
        let line = self.line_of(caret);
        // From the end of the line: its indent and its mark may change.
        let rest = self.line_end(line) - caret;
        let kinds = self.lines_of_blocks().to_vec();
        let texts: Vec<&str> = (0..self.starts.len()).map(|line| self.line_text(line)).collect();
        let (fresh, first) = blocks::carry(&kinds, &texts, lines.clone(), to);
        let at = first + line - lines.start;
        let end = fresh[..=at].iter().map(|line| line.len() + 1).sum::<usize>() - 1;
        let text = fresh.join("\n");
        let caret = end - rest.min(fresh[at].len());
        self.change_to(&text, (caret, caret));
        // It is under the mouse: the text stays where it is.
        self.reveal = false;
    }

    /// Shift + wheel at (`x`, `y`) of the picture: the table there when it is wider than the window, else the whole text
    /// when lines aren't wrapped. Logical pixels.
    pub fn scroll_sideways(&mut self, x: f32, y: f32, delta: f32) -> bool {
        if let Some((line, ..)) = self.line_under(x * self.style.scale, y * self.style.scale) {
            let boxed = self.ensure(line);
            if let Some(row) = boxed.row.as_ref().filter(|row| row.width > row.shown + 0.5) {
                let slide = (self.slide(&boxed) - delta * self.style.scale).clamp(0.0, row.width - row.shown);
                self.slides.insert(row.first, slide);
                return true;
            }
        }
        if self.style.wrap {
            return false;
        }
        self.scroll_x = (self.scroll_x - delta * self.style.scale).max(0.0);
        true
    }

    // ---- Drawing ----

    /// Room kept under the line the cursor comes to, and under the last line of the text, pixels: three lines, and more
    /// than what lies over the text in the corner.
    fn tail(&self) -> f32 {
        (self.line_height(self.mono_look()) * 3.0).max(self.style.foot * self.style.scale).ceil()
    }

    fn reveal_caret(&mut self) {
        let (x, y0, y1) = self.caret_box(self.focus);
        let quarter = self.height as f64 / 4.0;
        let margin = (self.line_height(self.mono_look()) as f64).min(quarter);
        let head = self.heights.lead.min(quarter);
        let foot = (self.tail() as f64).min(quarter);
        let (above, below) = std::mem::take(&mut self.clear);
        if y0 < self.scroll + if above { head } else { margin * 0.25 } {
            self.scroll = (y0 - head.max(margin * 0.25)).max(0.0);
        } else if below && y1 > self.scroll + self.height as f64 - foot {
            self.scroll = y1 - self.height as f64 + foot;
        } else if y1 > self.scroll + self.height as f64 - margin * 0.25 {
            self.scroll = y1 - self.height as f64 + margin;
        }
        if !self.style.wrap {
            let left = self.column_left();
            let visible = self.width - left - self.unit_px() * 4.0;
            let rel = x - left;
            if rel < self.scroll_x {
                self.scroll_x = (rel - visible * 0.25).max(0.0);
            } else if rel > self.scroll_x + visible {
                self.scroll_x = rel - visible * 0.75;
            }
        } else {
            self.scroll_x = 0.0;
        }
    }

    /// Marks the block under the mouse or in the hand, and with a line the place it would go to.
    fn draw_held(&mut self, canvas: &mut paint::Canvas, left: f32) {
        let Some((lines, to)) = self.held.as_ref().map(|held| (held.lines.clone(), held.to)) else { return };
        let accent = self.style.colors.accent;
        let faint = |alpha: u8| [accent[0], accent[1], accent[2], alpha];
        let (size, gap, thin) = (self.base_size(), self.unit_px() * 1.5, self.style.scale.round().max(1.0));
        let laid_out = self.look == Look::Markdown && self.view == View::Edit;
        let deep = |indent: usize| if laid_out { left + (indent / 2).min(8) as f32 * size * 1.5 } else { left };
        let first = self.ensure(lines.start);
        let (mut x0, mut x1) = (left, left + self.column_width());
        if let Some(row) = &first.row {
            (x0, x1) = (left + first.x, left + first.x + row.shown);
        } else if let Kind::Item { indent, .. } = self.kind(lines.start) {
            x0 = deep(indent as usize);
        }
        // Without the room a heading keeps above itself.
        let y0 = (self.heights.before(lines.start) - self.scroll) as f32 + (first.top - size * 0.15).max(0.0);
        let y1 = (self.heights.before(lines.end) - self.scroll) as f32;
        canvas.fill(x0 - gap, y0.round(), x1 + gap, y1.round(), faint(26), gap);
        canvas.frame(x0 - gap, y0.round(), x1 + gap, y1.round(), thin, faint(150), gap);
        if let Some(to) = to {
            let y = ((self.heights.before(to.from) + self.heights.before(to.to)) / 2.0 - self.scroll) as f32;
            let y = y.round().clamp(thin, self.height - thin);
            canvas.fill(deep(to.indent) - gap, y - thin, left + self.column_width() + gap, y + thin, accent, thin);
        }
    }

    /// The picture of what is on screen now.
    pub fn render(&mut self) -> Rendered {
        if self.reveal {
            self.reveal_caret();
            self.reveal = false;
        }
        self.clear = (false, false);
        // Whole pixels: between them every line would be rounded its own way and the text would tremble as it moves.
        let most = ((self.heights.total() + self.tail() as f64).ceil() - self.height as f64).max(0.0);
        self.scroll = self.scroll.round().clamp(0.0, most);
        let mut canvas = paint::Canvas::new(self.width as u32, self.height as u32);
        let left = self.column_left() - self.scroll_x;
        let (sel_a, sel_b) = self.ordered();
        let mut selection = self.style.colors.accent;
        selection[3] = 90;
        let mut found = self.style.colors.accent;
        found[3] = 60;
        let finder = self.finder.clone();
        let mut line = self.heights.find(self.scroll);
        let mut y = (self.heights.before(line) - self.scroll) as f32;
        let numbers = self.look == Look::Code && self.style.numbers;
        while line < self.starts.len() && y < self.height {
            let boxed = self.ensure(line);
            let top = y;
            let height = boxed.height;
            if top + height >= 0.0 {
                let slide = self.slide(&boxed);
                // A table is drawn from its own left edge, and only as much of it as fits.
                let base = left + boxed.row.as_ref().map_or(0.0, |_| boxed.x - slide);
                canvas.clip = boxed.row.as_ref().map(|row| (left + boxed.x, left + boxed.x + row.shown));
                for draw in &boxed.under {
                    match draw {
                        Draw::Rect { x0, y0, x1, y1, color, radius } => canvas.fill(base + x0, top + y0, base + x1, top + y1, *color, *radius),
                        Draw::Ring { cx, cy, radius, stroke, color } => canvas.ring(base + cx, top + cy, *radius, *stroke, *color),
                        Draw::Task { x, y, side, checked } => {
                            let colors = &self.style.colors;
                            let (x, y) = ((base + x).round(), (top + y).round());
                            let (right, bottom, radius) = (x + side, y + side, side * 0.28);
                            if *checked {
                                canvas.fill(x, y, right, bottom, colors.accent, radius);
                                let tick = [(4.0, 12.0), (9.0, 17.0), (20.0, 6.0)].map(|(a, b): (f32, f32)| (x + side * (0.5 + (a - 12.0) / 36.0), y + side * (0.5 + (b - 11.5) / 36.0)));
                                canvas.stroke(&tick, (side * 0.11).max(1.5), colors.accent_text);
                            } else {
                                canvas.fill(x, y, right, bottom, colors.surface, radius);
                                canvas.frame(x, y, right, bottom, self.style.scale.round().max(1.0), colors.muted, radius);
                            }
                        }
                    }
                }
                if let Some(finder) = &finder {
                    for matched in finder.find_iter(self.line_text(line)).take(2000) {
                        for (x0, y0, x1, y1) in boxed.areas(matched.range(), slide) {
                            canvas.fill(left + x0, top + y0, left + x1, top + y1, found, self.unit_px() * 0.5);
                        }
                    }
                }
                // The selection on this line.
                let start = self.starts[line];
                let end = self.line_end(line);
                if sel_a < sel_b && sel_a <= end && sel_b > start {
                    let a = sel_a.max(start) - start;
                    let b = sel_b.min(end) - start;
                    for (x0, y0, x1, y1) in boxed.areas(a..b, slide) {
                        canvas.fill(left + x0, top + y0, left + x1, top + y1, selection, 0.0);
                    }
                    if sel_b > end {
                        // The line break is selected too.
                        let (x, y0, _, y1) = boxed.caret(end - start, slide);
                        let (y0, y1) = if y1 - y0 < 2.0 { (top, top + height) } else { (top + y0, top + y1) };
                        canvas.fill(left + x, y0, left + x + self.base_size() * 0.4, y1, selection, 0.0);
                    }
                }
                match &boxed.row {
                    Some(row) => {
                        for cell in &row.cells {
                            canvas.layout(&mut self.glyphs, &cell.layout, base + cell.x, top + boxed.top);
                        }
                    }
                    None => canvas.layout(&mut self.glyphs, &boxed.layout, left + boxed.x, top + boxed.top),
                }
                canvas.clip = None;
                if let Some(row) = &boxed.row
                    && let Some((x0, y0, x1, y1)) = row.bar
                {
                    let share = (x1 - x0) / row.width;
                    let color = if self.sliding.is_some_and(|(first, _)| first == row.first) { self.style.colors.muted } else { self.style.colors.surface_active };
                    canvas.fill(left + x0, top + y0, left + x1, top + y1, self.style.colors.surface, (y1 - y0) / 2.0);
                    canvas.fill(left + x0 + slide * share, top + y0, left + x0 + (slide + row.shown) * share, top + y1, color, (y1 - y0) / 2.0);
                }
                if numbers {
                    let label = self.number(line);
                    let gap = self.unit_px() * 3.0;
                    let column = self.column_left() - gap;
                    let number_height = self.line_height(true);
                    canvas.layout(&mut self.glyphs, &label, column - label.width(), top + boxed.top + (number_height - label.height()) / 2.0);
                }
            }
            y += height;
            line += 1;
        }
        self.draw_held(&mut canvas, left);
        self.glyphs.trim();
        let caret = if self.editable() {
            let (x, y0, y1) = self.caret_box(self.focus);
            let scale = self.style.scale;
            let x = x - self.scroll_x;
            let y = (y0 - self.scroll) as f32;
            Some((x / scale, y / scale, (y1 - y0) as f32 / scale))
        } else {
            None
        };
        let scale = self.style.scale;
        Rendered {
            picture: canvas.pixels,
            content_height: (self.heights.total() + self.tail() as f64).ceil() as f32 / scale,
            scroll: self.scroll as f32 / scale,
            caret,
        }
    }
}

fn key_is(text: &str, k: Key) -> bool {
    let mut chars = text.chars();
    chars.next() == Some(key(k)) && chars.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Applies what the editor reports to a copy: the copy must stay the editor's text.
    fn follow(editor: &mut Editor, copy: &mut String) {
        for (range, with) in editor.take_edits() {
            copy.replace_range(range, &with);
        }
        assert_eq!(copy, &editor.text);
    }

    fn press_keys(editor: &mut Editor, copy: &mut String, keys: &[(&str, bool, bool)]) {
        for (text, control, shift) in keys {
            editor.key(text, *control, *shift, false);
            follow(editor, copy);
            editor.render();
        }
    }

    #[test]
    fn editing_across_blocks_keeps_the_text_whole() {
        let text = "# Заголовок\n\nАбзац с **жирным** и `кодом`, довольно длинный, чтобы перенестись на другую строку при узкой колонке.\n\n- первый пункт\n  продолжение\n- [ ] задача\n1. номер\n\n> цитата\n\n```rs\nfn main() {\n    let x = 1;\n}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n---\nконец";
        let mut editor = Editor::new();
        editor.set_viewport(500.0, 300.0);
        editor.load(text.into(), Look::Markdown, View::Edit, false, None, (0, 0));
        let mut copy = text.to_owned();
        for view in [View::Edit, View::Markup, View::Read, View::Edit] {
            editor.set_view(view, None);
            let shown = editor.render();
            assert!(shown.content_height > 0.0);
        }
        let s = |k: Key| String::from(key(k));
        let (down, right, enter, back, del) = (s(Key::DownArrow), s(Key::RightArrow), s(Key::Return), s(Key::Backspace), s(Key::Delete));
        // Down into the list, select across several blocks, type over the selection.
        press_keys(&mut editor, &mut copy, &[(&down, false, false), (&down, false, false), (&down, false, false), (&down, false, true), (&down, false, true), (&right, false, true), ("Ж", false, false)]);
        // Enter in an item, Tab, Shift+Tab, Backspace at the start of its text, Delete, undo, redo.
        let at = copy.find(" пункт").unwrap();
        editor.set_selection(at, at);
        press_keys(&mut editor, &mut copy, &[(&enter, false, false), ("x", false, false), (&s(Key::Tab), false, false), (&s(Key::Backtab), false, true), (&back, false, false), (&back, false, false), (&del, false, false)]);
        for _ in 0..12 {
            press_keys(&mut editor, &mut copy, &[("z", true, false)]);
        }
        assert_eq!(copy, text);
        for _ in 0..12 {
            press_keys(&mut editor, &mut copy, &[("y", true, false)]);
        }
        // Code: Enter after a brace goes one step deeper, a closing brace comes back.
        let code = "fn main() {\n    let x = 1;\n}";
        editor.load(code.into(), Look::Code, View::Edit, false, Some("rs"), (11, 11));
        let mut copy = code.to_owned();
        press_keys(&mut editor, &mut copy, &[(&enter, false, false), ("y", false, false), (&enter, false, false), ("}", false, false)]);
        assert!(copy.starts_with("fn main() {\n    y\n}"), "{copy:?}");
        // The whole text selected and removed, then the end of an empty text.
        press_keys(&mut editor, &mut copy, &[("a", true, false), (&back, false, false), (&back, false, false), (&s(Key::End), true, false)]);
        assert!(copy.is_empty());
        // Clicks and drags anywhere, the table's cells included.
        editor.load(text.into(), Look::Markdown, View::Edit, false, None, (0, 0));
        editor.render();
        for y in [5.0, 60.0, 120.0, 200.0, 290.0, 400.0] {
            editor.press(200.0, y, false, false);
            editor.drag(320.0, y + 70.0);
            editor.release(true);
            editor.render();
        }
        assert!(!editor.headings().is_empty());
    }

    /// The header of a table and its rows meet: the hidden `|---|` between them takes no height.
    #[test]
    fn a_table_has_no_gap_under_its_header() {
        let mut editor = Editor::new();
        editor.set_viewport(700.0, 400.0);
        editor.load("| a | b |\n|---|---|\n| 1 | 2 |\n\nконец".into(), Look::Markdown, View::Edit, false, None, (0, 0));
        editor.set_selection(editor.text.len(), editor.text.len());
        editor.render();
        assert!(editor.heights.values[1] < 1.0, "{}", editor.heights.values[1]);
        // With the cursor in the table its source is shown, the dashes too.
        editor.set_selection(0, 0);
        editor.render();
        assert!(editor.heights.values[1] > 10.0);
    }

    #[test]
    fn a_new_line_at_the_bottom_keeps_clear_of_the_status() {
        let mut editor = Editor::new();
        editor.set_style(Style { foot: 40.0, ..Style::default() });
        editor.set_viewport(700.0, 300.0);
        let text = vec!["строка"; 40].join("\n");
        editor.load(text.clone(), Look::Plain, View::Edit, false, None, (0, 0));
        editor.render();
        let room = editor.tail();
        assert!(room >= 40.0 && f64::from(room) >= (editor.heights.before(2) - editor.heights.before(1)) * 3.0 - 1.0, "{room}");
        // The lowest line that is whole on screen: typing in it moves nothing, a new line rises three lines above the edge.
        let line = (0..40).rev().find(|&i| editor.heights.before(i + 1) + 10.0 <= 300.0).unwrap();
        let end = editor.line_end(line);
        editor.set_selection(end, end);
        let still = editor.render().scroll;
        editor.key("ж", false, false, false);
        assert_eq!(editor.render().scroll, still);
        editor.key(&String::from(key(Key::Return)), false, false, false);
        let shown = editor.render();
        let (_, y, height) = shown.caret.unwrap();
        assert!(shown.scroll > still);
        assert!((300.0 - (y + height) - room).abs() < 2.0, "{y} {height}");
        // The wheel still takes the text down to the very edge.
        editor.set_scroll(still);
        assert_eq!(editor.render().scroll, still);
        // At the end of the text there is room for it too.
        editor.set_selection(editor.text.len(), editor.text.len());
        editor.render();
        editor.key(&String::from(key(Key::Return)), false, false, false);
        let (_, y, height) = editor.render().caret.unwrap();
        assert!(300.0 - (y + height) >= room - 2.0, "{y} {height}");
    }

    /// Moving down the cursor's line stays above the status, moving up — under the buttons at the top.
    #[test]
    fn the_line_moved_to_keeps_clear_of_the_corners() {
        let mut editor = Editor::new();
        editor.set_style(Style { head: 44.0, foot: 40.0, ..Style::default() });
        editor.set_viewport(700.0, 300.0);
        editor.load(vec!["строка"; 60].join("\n"), Look::Plain, View::Edit, false, None, (0, 0));
        // The text starts under the buttons and nothing is scrolled.
        let shown = editor.render();
        assert!(shown.scroll == 0.0 && shown.caret.unwrap().1 >= 44.0);
        let (down, up) = (String::from(key(Key::DownArrow)), String::from(key(Key::UpArrow)));
        for _ in 0..30 {
            editor.key(&down, false, false, false);
            let (_, y, height) = editor.render().caret.unwrap();
            assert!(y + height <= 300.0 - editor.tail() + 2.0, "{y} {height}");
        }
        for _ in 0..30 {
            editor.key(&up, false, false, false);
            assert!(editor.render().caret.unwrap().1 >= 43.0);
        }
        assert_eq!(editor.render().scroll, 0.0);
    }

    /// Up and down go through every row of lists, tables and the lines under them, and back the same way.
    #[test]
    fn the_cursor_goes_through_lists_row_by_row() {
        let text = "Абзац\n- один\n- два\n  - внутри\n- [ ] задача\n- [x] готово\n\n1. первый\n2. второй\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nконец";
        let mut editor = Editor::new();
        editor.set_viewport(700.0, 600.0);
        editor.load(text.into(), Look::Markdown, View::Edit, false, None, (4, 4));
        editor.render();
        let line = |editor: &Editor| editor.text[..editor.selection().1].matches('\n').count();
        let mut walk = |key_: Key, steps: usize| {
            let mut lines = vec![line(&editor)];
            for _ in 0..steps {
                editor.key(&String::from(key(key_)), false, false, false);
                editor.render();
                lines.push(line(&editor));
            }
            lines
        };
        let last = text.matches('\n').count();
        let mut down = walk(Key::DownArrow, last + 2);
        let mut up = walk(Key::UpArrow, last + 2);
        down.dedup();
        up.dedup();
        let rows: Vec<usize> = (0..=last).collect();
        assert_eq!(down, rows);
        assert_eq!(up, rows.into_iter().rev().collect::<Vec<_>>());
    }

    /// A tick far from the cursor leaves the page where it is, and so does going to another file and back.
    #[test]
    fn the_page_stays_where_it_was_scrolled() {
        let text = format!("начало\n{}", vec!["- [ ] дело"; 200].join("\n"));
        let mut editor = Editor::new();
        editor.set_viewport(700.0, 400.0);
        editor.load(text.clone(), Look::Markdown, View::Edit, false, None, (0, 0));
        editor.render();
        editor.set_scroll(2000.0);
        let still = editor.render().scroll;
        assert!(still > 1900.0);
        let (line, _) = editor.place();
        assert!(line > 20);
        let task = (0..700).step_by(2).map(|x| x as f32).find(|&x| {
            let before = editor.text.clone();
            editor.press(x, 200.0, false, false);
            editor.release(true);
            editor.text != before
        });
        assert!(task.is_some(), "a box is found and ticked");
        assert!(editor.text.contains("[x]"));
        assert!((editor.render().scroll - still).abs() < 1.0);

        let place = editor.place();
        editor.load("другой".into(), Look::Plain, View::Edit, false, None, (0, 0));
        editor.render();
        editor.load(text, Look::Markdown, View::Edit, false, None, (0, 0));
        editor.set_viewport(700.0, 400.0);
        editor.set_place(place);
        editor.render();
        let again = editor.place();
        assert!(again.0 == place.0 && (again.1 - place.1).abs() < 1.0, "{place:?} {again:?}");
        // Typing brings the cursor back.
        editor.key("ж", false, false, false);
        assert!(editor.render().scroll < 100.0);
    }

    fn typed(look: Look, start: &str, keys: &str) -> String {
        let mut editor = Editor::new();
        editor.set_viewport(700.0, 300.0);
        editor.set_dashes(true);
        editor.load(start.into(), look, View::Edit, false, None, (start.len(), start.len()));
        for letter in keys.chars() {
            let letter = match letter {
                '←' => String::from(key(Key::Backspace)),
                '⇧' => String::from(key(Key::Shift)),
                _ => letter.to_string(),
            };
            editor.key(&letter, false, false, false);
            editor.render();
        }
        editor.text.clone()
    }

    #[test]
    fn a_mark_at_the_start_of_a_line_gets_its_space() {
        let markdown = |keys: &str| typed(Look::Markdown, "", keys);
        assert_eq!(markdown("-а"), "- а");
        // The space goes on past the next sign, Shift let go between them or not.
        assert_eq!(markdown("##а"), "## а");
        assert_eq!(markdown("⇧#⇧#⇧#а"), "### а");
        // The space typed out of habit is the one that is there.
        assert_eq!(markdown("- а"), "- а");
        assert_eq!(markdown("-←5"), "-5");
        assert_eq!(markdown("---"), "---");
        assert_eq!(markdown("##а"), "## а");
        assert_eq!(markdown("#######"), "#######");
        assert_eq!(markdown("#←тег"), "#тег");
        assert_eq!(markdown("1.а"), "1. а");
        assert_eq!(markdown("1.5"), "1.5");
        assert_eq!(markdown("+7"), "+7");
        assert_eq!(markdown(">>а"), ">> а");
        assert_eq!(markdown("-[ ]а"), "- [ ] а");
        assert_eq!(markdown("а-б"), "а-б");
        // Not in a plain text and not in code.
        assert_eq!(typed(Look::Plain, "", "-а"), "-а");
        assert_eq!(typed(Look::Markdown, "```\n", "-а"), "```\n-а");
    }

    #[test]
    fn two_hyphens_become_a_dash() {
        assert_eq!(typed(Look::Plain, "", "а -- б"), "а — б");
        assert_eq!(typed(Look::Plain, "", "а --←"), "а --");
        assert_eq!(typed(Look::Plain, "", "-- да"), "— да");
        assert_eq!(typed(Look::Plain, "", "-----"), "-----");
        assert_eq!(typed(Look::Markdown, "а ", "--б"), "а —б");
        assert_eq!(typed(Look::Markdown, "`а ", "--"), "`а --");
        assert_eq!(typed(Look::Markdown, "| а |\n|", "---|"), "| а |\n|---|");
        assert_eq!(typed(Look::Markdown, "<!", "-- x"), "<!-- x");
        assert_eq!(typed(Look::Markdown, "https://a.b/c", "--d"), "https://a.b/c--d");
        assert_eq!(typed(Look::Code, "", "i--"), "i--");
    }

    /// The bullets, boxes and bars are drawn in the line being edited too: the cursor goes over their marks.
    #[test]
    fn the_cursor_goes_over_hidden_marks() {
        let mut editor = Editor::new();
        editor.set_viewport(700.0, 300.0);
        editor.load("абв\n- г\n- [ ] д\n1. е".into(), Look::Markdown, View::Edit, false, None, (0, 0));
        editor.render();
        let (left, home, right) = (String::from(key(Key::LeftArrow)), String::from(key(Key::Home)), String::from(key(Key::RightArrow)));
        let letter = |editor: &Editor, c: &str| editor.text.find(c).unwrap();
        let at = letter(&editor, "г");
        editor.set_selection(at, at);
        editor.key(&home, false, false, false);
        assert_eq!(editor.selection(), (at, at));
        editor.key(&left, false, false, false);
        assert_eq!(editor.selection().1, "абв".len());
        editor.key(&right, false, false, false);
        assert_eq!(editor.selection().1, at);
        // The end of a line and Delete: the next item joins without its mark.
        let end = at + "г".len();
        editor.set_selection(end, end);
        editor.key(&String::from(key(Key::Delete)), false, false, false);
        assert_eq!(editor.text, "абв\n- гд\n1. е");
        // A number is text: the cursor goes through it.
        let at = letter(&editor, "е");
        editor.set_selection(at, at);
        editor.key(&home, false, false, false);
        assert_eq!(editor.selection().1, letter(&editor, "1."));
        // The box of a task is ticked while its line is being edited.
        editor.load("- [ ] дело".into(), Look::Markdown, View::Edit, false, None, (10, 10));
        editor.render();
        let (x0, y0, x1, y1) = editor.ensure(0).check.unwrap();
        let left = editor.column_left();
        assert!(editor.press(left + (x0 + x1) / 2.0, (y0 + y1) / 2.0, false, false).edited);
        assert_eq!(editor.text, "- [x] дело");
    }

    #[test]
    fn columns_share_the_room() {
        assert_eq!(fit_columns(&[10.0, 20.0], &[5.0, 5.0], 50.0), [10.0, 20.0]);
        // The short one stays whole, the long ones share the rest.
        assert_eq!(fit_columns(&[10.0, 200.0, 300.0], &[5.0, 20.0, 20.0], 110.0), [10.0, 50.0, 50.0]);
        // Nobody gets less than its least: the table is wider than the room.
        assert_eq!(fit_columns(&[200.0, 300.0], &[60.0, 80.0], 100.0), [60.0, 80.0]);
        assert!(fit_columns(&[], &[], 100.0).is_empty());
    }

    /// Every cell stays in its column, code in it or not; a table that doesn't fit moves sideways under its bar.
    #[test]
    fn wide_tables_stay_in_the_window() {
        let long = "очень длинное описание того, что лежит в этой колонке, оно не помещается в окно ".repeat(3);
        let text = format!("| Файл | Что |\n|---|---|\n| `core/src/window.rs` и `main.rs` | {long} |\n| x | `{long}` |\n\nконец");
        let mut editor = Editor::new();
        editor.set_viewport(700.0, 400.0);
        editor.load(text.clone(), Look::Markdown, View::Edit, false, None, (text.len(), text.len()));
        editor.render();
        for line in [0, 2, 3] {
            let boxed = editor.ensure(line);
            let row = boxed.row.as_ref().unwrap();
            assert!(row.width <= 700.0 && row.bar.is_none());
            for (cell, edge) in row.cells.iter().zip(&row.edges) {
                assert!(cell.x + cell.layout.width() <= *edge, "{} {} {edge}", cell.x, cell.layout.width());
            }
        }
        // The text of the long cell wraps.
        assert!(editor.heights.values[2] > editor.heights.values[0] * 1.8);
        // A click in the second column of the second row lands in its text.
        let y = editor.heights.before(2) as f32 + 12.0;
        let x = editor.column_left() + editor.ensure(2).row.as_ref().unwrap().cells[1].x + 30.0;
        editor.press(x, y, false, false);
        editor.release(true);
        assert!(editor.selection().1 > text.find("очень").unwrap());

        let many = |cell: &str| format!("|{}\n", format!(" {cell} |").repeat(24));
        let text = format!("{}{}{}\nконец", many("колонка"), many("---"), many("значение"));
        editor.load(text.clone(), Look::Markdown, View::Edit, false, None, (text.len(), text.len()));
        editor.render();
        let boxed = editor.ensure(2);
        let row = boxed.row.as_ref().unwrap();
        assert!(row.width > 700.0 && row.shown <= 700.0 && row.bar.is_some());
        let y = editor.heights.before(2) as f32 + 10.0;
        assert!(editor.scroll_sideways(300.0, y, -120.0));
        assert_eq!(editor.slide(&boxed), 120.0);
        // The bar is dragged.
        let bar = editor.heights.before(2) as f32 + row.bar.unwrap().1 + 1.0;
        editor.press(300.0, bar, false, false);
        let was = editor.slide(&boxed);
        editor.drag(320.0, bar);
        assert!(editor.slide(&boxed) > was + 20.0);
        editor.release(true);
        // Beside the table the wheel belongs to the page.
        assert!(!editor.scroll_sideways(300.0, 390.0, -120.0));
        // The table keeps its place when lines come above it.
        let text = format!("верх\n\n{text}");
        editor.load(text.clone(), Look::Markdown, View::Edit, false, None, (text.len(), text.len()));
        editor.render();
        let y = editor.heights.before(4) as f32 + 10.0;
        assert!(editor.scroll_sideways(300.0, y, -120.0));
        editor.set_selection(0, 0);
        editor.key(&String::from(key(Key::Return)), false, false, false);
        assert_eq!(editor.slides.get(&3), Some(&120.0));
    }

    #[test]
    fn the_text_goes_on_while_it_is_selected_at_the_edge() {
        let mut editor = Editor::new();
        editor.set_viewport(700.0, 300.0);
        editor.load(vec!["строка"; 200].join("\n"), Look::Plain, View::Edit, false, None, (0, 0));
        editor.render();
        editor.press(100.0, 100.0, false, false);
        // Held where it was pressed, nothing moves; it does from the third line above the edge.
        assert!(!editor.drag_on(0.016));
        editor.drag(120.0, 300.0 - editor.tail() + 4.0);
        assert!(editor.drag_on(0.016));
        editor.drag(120.0, 296.0);
        let before = editor.selection().1;
        for _ in 0..30 {
            assert!(editor.drag_on(0.016));
        }
        assert!(editor.render().scroll > 50.0);
        assert!(editor.selection().1 > before);
        editor.drag(120.0, 150.0);
        assert!(!editor.drag_on(0.016));
        for _ in 0..500 {
            editor.drag(120.0, -40.0);
            editor.drag_on(0.05);
        }
        assert_eq!(editor.render().scroll, 0.0);
        editor.release(true);
    }

    /// With Alt held a block goes to another place, in one step of the history, and the cursor with it.
    #[test]
    fn a_block_goes_where_it_is_put() {
        let text = "первый\n\n1. один\n2. два\n\nпоследний";
        let mut editor = Editor::new();
        let mut copy = text.to_owned();
        editor.set_viewport(700.0, 400.0);
        editor.load(text.into(), Look::Markdown, View::Edit, false, None, (4, 4));
        editor.render();
        let middle = |editor: &Editor, line: usize| ((editor.heights.before(line) + editor.heights.before(line + 1)) / 2.0) as f32;
        let x = editor.column_left() + 40.0;
        assert!(editor.reach(Some((x, middle(&editor, 3)))) && !editor.reach(Some((x + 1.0, middle(&editor, 3)))));
        assert_eq!(editor.block_hold(), Hold::Near);
        assert!(editor.reach(Some((x, middle(&editor, 1)))) && editor.block_hold() == Hold::None);
        // Pressed and let go: the cursor comes there. With Shift the selection goes up to there, as anywhere.
        editor.press(x, middle(&editor, 2), false, true);
        editor.release(true);
        assert!(editor.selection().0 > 14 && editor.selection().0 == editor.selection().1, "{:?}", editor.selection());
        editor.set_selection(4, 4);
        // A little aside, or it is a double click.
        editor.press(x + 8.0, middle(&editor, 2), true, false);
        editor.release(true);
        assert!(editor.selection().0 == 4 && editor.selection().1 > 14, "{:?}", editor.selection());
        // Carried and put back; then with Esc.
        for esc in [false, true] {
            editor.press(x, middle(&editor, 3), false, true);
            editor.drag(x, middle(&editor, 2) - 4.0);
            assert_eq!(editor.block_hold(), Hold::Carried);
            editor.render();
            if esc {
                assert!(editor.key(&String::from(key(Key::Escape)), false, true, false).handled);
            }
            assert!(!editor.release(false).edited);
        }
        assert_eq!(editor.text, text);
        editor.press(x, middle(&editor, 3), false, true);
        editor.drag(x, middle(&editor, 2) - 4.0);
        assert!(editor.release(true).edited);
        follow(&mut editor, &mut copy);
        assert_eq!(copy, "первый\n\n1. два\n2. один\n\nпоследний");
        assert_eq!(editor.line_of(editor.selection().1), 2);
        assert!(editor.undo());
        assert_eq!((editor.text.as_str(), editor.selection().0), (text, 4));
        // Reading, there is nothing to carry.
        editor.set_view(View::Read, None);
        assert!(!editor.reach(Some((x, middle(&editor, 3)))));
    }

    /// A tab left, or carried to another window, has its Ctrl+Z when it is loaded again.
    #[test]
    fn the_history_goes_along() {
        let mut editor = Editor::new();
        editor.set_viewport(700.0, 400.0);
        editor.load("abc".into(), Look::Plain, View::Edit, false, None, (3, 3));
        editor.key("d", false, false, false);
        editor.key("e", false, false, false);
        editor.rewrite("ABCde");
        let kept: History = serde_json::from_slice(&serde_json::to_vec(editor.history()).unwrap()).unwrap();
        let mut other = Editor::new();
        other.set_viewport(700.0, 400.0);
        other.load(editor.text.clone(), Look::Plain, View::Edit, false, None, editor.selection());
        other.set_history(kept);
        other.key("f", false, false, false);
        assert_eq!(other.text, "ABCdef");
        for wanted in ["ABCde", "abcde", "abc"] {
            assert!(other.undo());
            assert_eq!(other.text, wanted);
        }
        assert!(!other.undo() && other.redo() && other.redo());
        assert_eq!(other.text, "ABCde");
        other.rewrite("ёABCdeё");
        other.rewrite("ЁABCdeё");
        assert_eq!(other.text, "ЁABCdeё");
    }

    #[test]
    fn links_are_found_under_the_mouse() {
        let mut editor = Editor::new();
        editor.set_viewport(700.0, 300.0);
        let text = "[Vision](Vision.md) и https://slint.dev/docs, конец";
        editor.load(text.into(), Look::Markdown, View::Read, false, None, (0, 0));
        editor.render();
        let left = editor.column_left();
        assert_eq!(editor.link_at(left + 10.0, 8.0).as_deref(), Some("Vision.md"));
        let boxed = editor.ensure(0);
        let (x, ..) = boxed.caret(text.find("slint").unwrap(), 0.0);
        assert_eq!(editor.link_at(left + x, 8.0).as_deref(), Some("https://slint.dev/docs"));
        // After the end of the line and under it there is nothing.
        assert_eq!(editor.link_at(690.0, 8.0), None);
        assert_eq!(editor.link_at(left + 10.0, 200.0), None);
    }

    #[test]
    fn a_match_is_shown_without_the_markup_around_it() {
        let mut editor = Editor::new();
        editor.set_viewport(700.0, 300.0);
        let text = "| a | b |\n|---|---|\n| один | два |\n\n[текст](адрес)";
        editor.load(text.into(), Look::Markdown, View::Edit, false, None, (text.len(), text.len()));
        editor.set_finder(Some(regex::RegexBuilder::new("один").case_insensitive(true).build().unwrap()));
        let at = text.find("один").unwrap();
        editor.show_match(at, at + "один".len());
        editor.render();
        assert!(editor.ensure(2).row.is_some());
        // The address of a link is seen only with its markup.
        let at = text.find("адрес").unwrap();
        editor.show_match(at, at + "адрес".len());
        assert!(editor.ensure(4).active);
        editor.set_finder(None);
    }

    #[test]
    fn another_look_keeps_the_text_and_the_history() {
        let mut editor = Editor::new();
        editor.set_viewport(700.0, 300.0);
        editor.load(String::new(), Look::Plain, View::Edit, false, None, (0, 0));
        for letter in ["#", " ", "a"] {
            editor.key(letter, false, false, false);
        }
        assert!(editor.headings().is_empty());
        editor.set_look(Look::Markdown, View::Edit, None);
        editor.render();
        assert_eq!(editor.text, "# a");
        assert_eq!(editor.selection(), (3, 3));
        assert_eq!(editor.headings().len(), 1);
        while editor.key("z", true, false, false).edited {}
        assert_eq!(editor.text, "");
    }

    /// The files of `SCRIPTORA_FILES` (through `;`), or the samples below, in every look and view: at several widths and
    /// scales, scrolled through, clicked and edited at random. Whatever the file is, nothing may panic.
    #[test]
    fn any_file_in_every_view_never_panics() {
        let samples = [
            "", "\n", "\n\n\n", "#", "# ", "-", "- ", "- [ ]", "- [x] ", "1.", "1. ", ">", "> ", ">>", "```", "```\n", "```rs\n```", "~~~\nx", "|", "||", "|a", "|a|\n|-|",
            "|a|b|\n|---|---|\n|1|\n|1|2|3|\n|||\n", "| `a|b` | **x** |\n|:-:|--:|\n| [t](u) | <br> |", "**", "****", "**a", "`", "``", "[a](", "[[a|b]]", "![](x)", "---", "***\n---\n___",
            "\u{feff}# x", "a\u{301}\u{200d}👩‍👩‍👧‍👦 🇱🇻 **👩‍👩‍👧‍👦** `é`", "עברית **אב** english\nالعربية", "\ta\tb\n\t- x\n\t\t- y\n    code", "a\r\nb\r\n", "\0\u{1}\u{7f}", "- a\n\n  b\n\n    c\n1. d\n   - e\n     > f",
            "E:\\Силентиум\\Ж **ж**\\", "\\*a\\*\\👩 [\\я](\\ю)", "# **a** `b` [c](d)\n## \n### x ###\n", "| a |\n| - |\n\n| b |", "```md\n| a |\n```\n- ```\n  x\n  ```",
        ];
        let mut files: Vec<(String, bool)> = samples.iter().map(|s| (s.to_string(), true)).collect();
        files.push((samples.join("\n\n"), true));
        if let Ok(list) = std::env::var("SCRIPTORA_FILES") {
            for path in list.split(';') {
                files.push((String::from_utf8_lossy(&std::fs::read(path).unwrap()).replace("\r\n", "\n"), path.ends_with(".md")));
            }
        }
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut random = move |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below.max(1) as u64) as usize
        };
        let named: Vec<String> = [
            Key::DownArrow, Key::UpArrow, Key::LeftArrow, Key::RightArrow, Key::Home, Key::End, Key::PageDown, Key::PageUp, Key::Return,
            Key::Backspace, Key::Delete, Key::Tab, Key::Backtab,
        ]
        .into_iter()
        .map(|k| String::from(key(k)))
        .collect();
        for (text, markdown) in files {
            let looks: &[(Look, View)] = if markdown {
                &[(Look::Markdown, View::Edit), (Look::Markdown, View::Markup), (Look::Markdown, View::Read), (Look::Code, View::Edit), (Look::Plain, View::Edit)]
            } else {
                &[(Look::Code, View::Edit), (Look::Plain, View::Edit)]
            };
            for &(look, view) in looks {
                let mut editor = Editor::new();
                editor.load(text.clone(), look, view, false, None, (random(text.len() + 1), random(text.len() + 1)));
                for (width, height, scale, wrap) in [(0.0, 0.0, 1.0, true), (900.0, 600.0, 1.0, true), (120.0, 90.0, 1.5, true), (640.0, 480.0, 1.25, false)] {
                    editor.set_style(Style { scale, wrap, ..Style::default() });
                    editor.set_viewport(width, height);
                    let mut total = editor.render().content_height;
                    for step in 0..12 {
                        editor.set_scroll(total * step as f32 / 10.0);
                        total = editor.render().content_height;
                    }
                }
                let mut copy = text.clone();
                for _ in 0..60 {
                    match random(8) {
                        0 => {
                            editor.reach((random(2) == 0).then(|| (random(700) as f32, random(500) as f32)));
                            editor.render();
                            editor.press(random(700) as f32, random(500) as f32, random(2) == 0, random(4) == 0);
                            editor.drag(random(700) as f32, random(600) as f32);
                            editor.drag_on(0.016);
                            editor.render();
                            editor.release(random(4) != 0);
                        }
                        1 => editor.set_selection(random(copy.len() + 1), random(copy.len() + 1)),
                        2 => drop(editor.key(["z", "y", "a"][random(3)], true, false, false)),
                        3 | 4 => drop(editor.key(["#", " ", "-", "*", "`", "|", ">", "[", "1", ".", "\n", "ж", "👩‍👧"][random(13)], false, false, false)),
                        5 => editor.set_view([View::Edit, View::Markup, View::Read][random(3)], None),
                        _ => drop(editor.key(&named[random(named.len())], random(4) == 0, random(3) == 0, false)),
                    }
                    follow(&mut editor, &mut copy);
                    editor.position();
                    editor.headings();
                    editor.render();
                }
            }
        }
    }
    #[test]
    fn heights_sum_and_find() {
        let mut heights = Heights { values: vec![10.0, 20.0, 30.0, 40.0], ..Heights::default() };
        heights.rebuild();
        assert_eq!(heights.before(2), 30.0);
        assert_eq!(heights.total(), 100.0);
        assert_eq!(heights.find(0.0), 0);
        assert_eq!(heights.find(29.0), 1);
        assert_eq!(heights.find(30.0), 2);
        assert_eq!(heights.find(500.0), 3);
        heights.set(1, 5.0);
        assert_eq!(heights.before(3), 45.0);
        assert_eq!(heights.find(15.0), 2);
    }
}

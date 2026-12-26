#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod carry;
mod editor;
mod handoff;
mod highlight;
mod names;
mod reader;
mod shutdown;
mod slots;
#[path = "../core/src/app_theme.rs"]
mod app_theme;
#[cfg(feature = "dev")]
#[path = "../core/src/headless.rs"]
mod headless;
#[path = "../core/src/mod.rs"]
mod silentium;
#[path = "../core/src/update.rs"]
mod update;
#[path = "../core/src/source_watch.rs"]
#[allow(dead_code)]
mod source_watch;
#[path = "../core/text/src/mod.rs"]
mod text;

use std::cell::{Cell, RefCell};
use std::io::{self, Read};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::event::{Ime, WindowEvent};
use slint::{CloseRequestResponse, ComponentHandle, Image, Model, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel};

use editor::{Editor, Look, View};
use silentium::theme_switch::Front;
use text::encoding::{self, Encoding, Ending};
use text::markdown::Mode;

slint::include_modules!();

const APP_NAME: &str = "Scriptora";
const LARGE_FILE: u64 = 20 * 1024 * 1024;
const READ_ONLY: u64 = 500 * 1024 * 1024;
/// Longer code is shown without colors: highlighting it would take too long.
const HIGHLIGHT_LIMIT: usize = 200_000;
/// The matches of a search in a longer text are counted aside, bytes.
const COUNT_ASIDE: usize = 1_000_000;
/// How many closed tabs come back with Ctrl+T.
const CLOSED: usize = 20;
/// What a link to a file opens in its own program; the rest is only shown in its folder.
const VIEWED: [&str; 15] = ["png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "avif", "pdf", "mp4", "mkv", "webm", "mov", "mp3", "wav"];

thread_local! {
    static TOAST: Timer = Timer::default();
}

/// A short message over the text, gone by itself.
fn toast(window: &MainWindow, text: impl Into<SharedString>) {
    window.set_toast(text.into());
    window.set_toast_shown(true);
    let weak = window.as_weak();
    TOAST.with(|timer| {
        timer.start(TimerMode::SingleShot, Duration::from_secs(4), move || {
            if let Some(window) = weak.upgrade() {
                window.set_toast_shown(false);
            }
        });
    });
}

#[derive(Deserialize, Serialize)]
#[serde(default)]
struct Settings {
    wrap: bool,
    numbers: bool,
    zoom: f32,
    /// Closing the window asks nothing: the tabs and what isn't saved in them wait for the next start.
    keep_tabs: bool,
    /// A file opened from Explorer gets a window of its own instead of a tab in the last one.
    new_window: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { wrap: true, numbers: true, zoom: 1.0, keep_tabs: false, new_window: false }
    }
}

impl Settings {
    fn of(window: &MainWindow) -> Self {
        Self {
            wrap: window.get_wrap(),
            numbers: window.get_numbers(),
            zoom: window.get_zoom(),
            keep_tabs: window.get_keep_tabs(),
            new_window: window.get_new_window(),
        }
    }

    fn read(path: Option<&Path>) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(path?).ok()?).ok()
    }

    fn load(path: Option<&Path>) -> Self {
        Self::read(path).unwrap_or_default()
    }

    fn save(&self, path: Option<&Path>) {
        if let Some(path) = path
            && let Ok(bytes) = serde_json::to_vec_pretty(self)
        {
            let _ = silentium::files::keep(path, &bytes);
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Document {
    path: Option<PathBuf>,
    /// The name given to a tab that has no file yet.
    title: Option<String>,
    /// The format chosen in «Конвертировать», `txt` or `md`: the file gets it when the tab is saved.
    convert: Option<String>,
    text: String,
    encoding: Encoding,
    ending: Ending,
    mode: Mode,
    dirty: bool,
    readonly: bool,
    large: bool,
    stamp: Option<SystemTime>,
    file_size: Option<u64>,
    /// Where the cursor was and what the window showed (`Editor::place`): the tab opens there again.
    selection: (usize, usize),
    place: Option<(usize, f32)>,
    /// What Ctrl+Z gives back, while another tab is in the editor. The drafts do without it.
    #[serde(skip)]
    history: editor::History,
}

/// A tab on its way to another window. For one of its own, also where that is: left, top, width, height, pixels.
#[derive(Deserialize, Serialize)]
struct Carried {
    tab: Document,
    history: editor::History,
    window: (i32, i32, u32, u32),
}

impl Carried {
    /// What this program was started with to open the tab (`Workspace::tear_off`).
    const OPTION: &str = "--carried";

    fn read(args: &[PathBuf]) -> Option<(Self, PathBuf)> {
        let [option, path] = args else { return None };
        let found = option == Path::new(Self::OPTION);
        found.then(|| serde_json::from_slice(&std::fs::read(path).ok()?).ok()).flatten().map(|carried| (carried, path.clone()))
    }

    fn tab(self) -> Document {
        Document { history: self.history, ..self.tab }
    }
}

impl Document {
    fn open(path: PathBuf) -> io::Result<Self> {
        let file = std::fs::File::open(&path)?;
        let metadata = file.metadata()?;
        let size = metadata.len();
        let capped = size > READ_ONLY;
        let mut bytes = Vec::new();
        file.take(if capped { 1024 * 1024 } else { READ_ONLY + 1 }).read_to_end(&mut bytes)?;
        if capped {
            // The first megabyte may end inside a character.
            while std::str::from_utf8(&bytes).is_err_and(|e| e.error_len().is_none()) {
                bytes.pop();
            }
        }
        let (text, encoding, ending) = encoding::decode(&bytes)?;
        Ok(Self {
            path: Some(path),
            text,
            encoding,
            ending,
            readonly: capped,
            large: size > LARGE_FILE,
            stamp: metadata.modified().ok(),
            file_size: Some(size),
            ..Self::default()
        })
    }

    /// Its file was read again: what the user did in the tab besides stays.
    fn refresh(&mut self, fresh: Self) {
        let history = if fresh.text == self.text { std::mem::take(&mut self.history) } else { Default::default() };
        *self = Self { mode: self.mode, selection: self.selection, place: self.place, history, ..fresh };
    }

    /// The file as it is, or will be when the tab is saved.
    fn target(&self) -> Option<PathBuf> {
        let path = self.path.as_ref()?;
        Some(self.convert.as_ref().map_or_else(|| path.clone(), |extension| path.with_extension(extension)))
    }

    fn name(&self) -> String {
        match self.target().as_deref().and_then(Path::file_name) {
            Some(name) => name.to_string_lossy().into_owned(),
            None => self.title.clone().unwrap_or_else(|| "Без имени".into()),
        }
    }

    /// The name «Save as» starts with.
    fn suggested(&self) -> PathBuf {
        self.target().unwrap_or_else(|| self.title.as_deref().unwrap_or("Без имени.txt").into())
    }

    /// The tab has a dot: it differs from its file.
    fn changed(&self) -> bool {
        self.dirty || self.convert.is_some()
    }

    /// A new tab nothing was done with.
    fn blank(&self) -> bool {
        self.path.is_none() && self.title.is_none() && !self.dirty && self.text.is_empty()
    }

    /// There is something to lose: a tab without a file and without text is nothing.
    fn unsaved(&self) -> bool {
        self.changed() && !self.readonly && (self.path.is_some() || !self.text.is_empty())
    }

    /// The format the tab's menu marks: 0 text, 1 Markdown, -1 another one, which isn't switched.
    fn format(&self) -> i32 {
        format_of(&self.suggested())
    }

    /// The extension, or the name of a file that is all extension (`.gitignore`).
    fn extension(&self) -> Option<String> {
        let path = self.target().or_else(|| self.title.as_ref().map(PathBuf::from))?;
        match path.extension() {
            Some(ext) => Some(ext.to_string_lossy().into_owned()),
            None => path.file_name().map(|name| name.to_string_lossy().trim_start_matches('.').to_owned()),
        }
    }

    fn markdown(&self) -> bool {
        !self.large && self.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
    }

    fn language(&self) -> Option<&'static str> {
        if self.large {
            return None;
        }
        self.extension().as_deref().and_then(text::languages::token)
    }

    fn kind(&self) -> Kind {
        if self.markdown() {
            Kind::Markdown
        } else if self.language().is_some() {
            Kind::Code
        } else {
            Kind::Plain
        }
    }

    /// The mode as the window's switch shows it: Markdown 0 editing, 1 markup, 2 reading; code 0 plain, 1 colored.
    fn mode_index(&self) -> i32 {
        match (self.kind(), self.mode) {
            (Kind::Code, Mode::Source) => 0,
            (Kind::Code, _) => 1,
            (_, Mode::Live) => 0,
            (_, Mode::Source) => 1,
            (_, Mode::Read) => 2,
        }
    }

    /// How the editor shows it: the look, the view, the language to color.
    fn presentation(&self) -> (Look, View, Option<&'static str>) {
        match self.kind() {
            Kind::Markdown => (
                Look::Markdown,
                match self.mode {
                    Mode::Live => View::Edit,
                    Mode::Source => View::Markup,
                    Mode::Read => View::Read,
                },
                None,
            ),
            Kind::Code => (Look::Code, View::Edit, self.language().filter(|_| self.mode != Mode::Source)),
            Kind::Plain => (Look::Plain, View::Edit, None),
        }
    }

    fn stamp(&self) -> Option<(SystemTime, u64)> {
        self.stamp.zip(self.file_size)
    }
}

/// 0 text, 1 Markdown, -1 anything else.
fn format_of(path: &Path) -> i32 {
    match path.extension().map(|ext| ext.to_string_lossy().to_ascii_lowercase()).as_deref() {
        Some("txt") => 0,
        Some("md" | "markdown") => 1,
        _ => -1,
    }
}

/// One file, however its path is written.
fn same_file(one: &Path, other: &Path) -> bool {
    let plain = |path: &Path| std::path::absolute(path).unwrap_or_else(|_| path.into()).to_string_lossy().to_lowercase();
    one == other || plain(one) == plain(other)
}

fn disk_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

#[derive(Default, Deserialize, Serialize)]
struct Session {
    tabs: Vec<Document>,
    active: usize,
}

impl Session {
    fn load(path: Option<&Path>) -> Self {
        let mut session: Self =
            path.and_then(|path| std::fs::read(path).ok()).and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        for doc in &mut session.tabs {
            if !doc.dirty
                && let Some(path) = doc.path.clone()
                && let Ok(fresh) = Document::open(path)
            {
                doc.refresh(fresh);
            }
        }
        session.settle();
        session
    }

    /// The tab with this file.
    fn find(&self, path: Option<&Path>) -> Option<usize> {
        let path = path?;
        self.tabs.iter().position(|tab| tab.path.as_deref().is_some_and(|own| same_file(own, path)))
    }

    fn settle(&mut self) {
        if self.tabs.is_empty() {
            self.tabs.push(Document::default());
        }
        self.active = self.active.min(self.tabs.len() - 1);
    }

    /// Takes over the tabs of a window that is gone; a file open here already comes along only with its edits.
    fn adopt(&mut self, other: Self) {
        for doc in other.tabs {
            let known = self.find(doc.path.as_deref()).is_some();
            let blank = doc.path.is_none() && doc.text.is_empty();
            if doc.unsaved() || !known && !blank {
                self.tabs.push(doc);
            }
        }
        if self.tabs.len() > 1 && self.tabs[0].path.is_none() && self.tabs[0].text.is_empty() {
            self.tabs.remove(0);
            self.active = self.active.saturating_sub(1);
        }
        self.settle();
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        silentium::files::keep(path, &serde_json::to_vec(self)?)
    }

    fn active(&self) -> &Document {
        &self.tabs[self.active]
    }
    fn active_mut(&mut self) -> &mut Document {
        &mut self.tabs[self.active]
    }
}

type Colors = Vec<Option<Vec<(Range<usize>, editor::Color)>>>;
type Job = (u64, String, &'static str, bool);

/// Colors code in its own thread: a long file takes a while.
struct Highlighter {
    generation: Arc<AtomicU64>,
    send: Sender<Job>,
    ready: Arc<Mutex<Option<(u64, Colors)>>>,
}

impl Highlighter {
    fn spawn(ui: slint::Weak<MainWindow>) -> Self {
        let generation = Arc::new(AtomicU64::new(0));
        let ready = Arc::new(Mutex::new(None));
        let (send, receive) = mpsc::channel::<Job>();
        let (current, slot) = (Arc::clone(&generation), Arc::clone(&ready));
        std::thread::spawn(move || {
            let light = std::cell::OnceCell::new();
            let dark = std::cell::OnceCell::new();
            while let Ok(job) = receive.recv() {
                let (index, text, language, night) = receive.try_iter().last().unwrap_or(job);
                if index != current.load(Ordering::Relaxed) {
                    continue;
                }
                let palette = if night { &dark } else { &light }.get_or_init(|| highlight::Palette::from_theme(night));
                // A text the grammar fails on stays without colors.
                let Ok(colors) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| highlight::all(&text, language, palette))) else { continue };
                if index == current.load(Ordering::Relaxed) {
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some((index, colors));
                    let _ = ui.upgrade_in_event_loop(|window| window.invoke_highlighted());
                }
            }
        });
        Self { generation, send, ready }
    }

    fn show(&self, text: &str, language: &'static str, dark: bool) {
        let index = self.invalidate();
        let _ = self.send.send((index, text.to_owned(), language, dark));
    }

    /// Results still on their way are for a text that is gone.
    fn invalidate(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    fn take(&self) -> Option<Colors> {
        let (index, colors) = self.ready.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        (index == self.generation.load(Ordering::Relaxed)).then_some(colors)
    }
}

/// What is looked for in the text.
#[derive(Default)]
struct Search {
    finder: Option<regex::Regex>,
    /// Where looking starts from while the words are being typed: the cursor when the field was opened.
    from: usize,
    /// The starts of all matches; `None` while they are being counted.
    starts: Option<Vec<usize>>,
}

/// Counts the matches in a long text aside.
#[derive(Default)]
struct Counter {
    generation: Arc<AtomicU64>,
    ready: Arc<Mutex<Option<(u64, Vec<usize>)>>>,
}

impl Counter {
    /// Counts still going on are for something that is gone.
    fn start(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    fn count(&self, ui: slint::Weak<MainWindow>, finder: regex::Regex, text: String) {
        let index = self.start();
        let (current, slot) = (Arc::clone(&self.generation), Arc::clone(&self.ready));
        std::thread::spawn(move || {
            let mut starts = Vec::new();
            for found in finder.find_iter(&text) {
                if starts.len() % 1024 == 0 && index != current.load(Ordering::Relaxed) {
                    return;
                }
                starts.push(found.start());
            }
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some((index, starts));
            let _ = ui.upgrade_in_event_loop(|window| window.invoke_matches_counted());
        });
    }

    fn take(&self) -> Option<Vec<usize>> {
        let (index, starts) = self.ready.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        (index == self.generation.load(Ordering::Relaxed)).then_some(starts)
    }
}

/// Puts the picture in the old colors and the one in the new ones together, as far as the new theme has come.
/// `left`, `top`: where the picture is in the window, `step`: the size of its pixel, logical pixels.
fn blend(front: &Front, old: &SharedPixelBuffer<Rgba8Pixel>, new: &SharedPixelBuffer<Rgba8Pixel>, left: f32, top: f32, step: f32) -> SharedPixelBuffer<Rgba8Pixel> {
    let (width, height) = (new.width(), new.height());
    let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    let row = width as usize;
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(4);
    let band = (height as usize).div_ceil(threads).max(1);
    let (old, new) = (old.as_slice(), new.as_slice());
    std::thread::scope(|scope| {
        for (index, part) in out.make_mut_slice().chunks_mut(band * row).enumerate() {
            scope.spawn(move || {
                for (line, target) in part.chunks_mut(row).enumerate() {
                    let y = index * band + line;
                    let at = y * row..(y + 1) * row;
                    front.blend_row(&old[at.clone()], &new[at], target, left, top + (y as f32 + 0.5) * step, step);
                }
            });
        }
    });
    out
}

/// `Заметки%20о%20важном.md` → `Заметки о важном.md`.
fn decoded(address: &str) -> String {
    let bytes = address.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let code = (bytes[at] == b'%').then(|| address.get(at + 1..at + 3)).flatten().and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(code.unwrap_or(bytes[at]));
        at += if code.is_some() { 3 } else { 1 };
    }
    String::from_utf8(out).unwrap_or_else(|_| address.to_owned())
}

/// A heading as links to it write it: `#быстрый-старт`.
fn anchor(title: &str) -> String {
    title.to_lowercase().chars().filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_')).map(|c| if c == ' ' { '-' } else { c }).collect()
}

/// Hands an address or a file to its own program.
fn open_outside(target: &std::ffi::OsStr) -> bool {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{HSTRING, PCWSTR, w};
    // SAFETY: the text lives throughout the call.
    unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(target), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) }.0 as isize > 32
}

fn show_in_folder(path: &Path) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", path.display())).spawn();
}

fn rgba(color: slint::Color) -> editor::Color {
    [color.red(), color.green(), color.blue(), color.alpha()]
}

/// The picture in the old colors goes along with the text moved up by `rows`; what comes in at the edge is known only
/// in the new ones.
fn moved(old: &SharedPixelBuffer<Rgba8Pixel>, new: &SharedPixelBuffer<Rgba8Pixel>, rows: i32) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut out = new.clone();
    let (width, height) = (old.width() as usize, old.height() as i32);
    let (from, to) = (rows.clamp(0, height), (height + rows).clamp(0, height));
    if from < to {
        let kept = &old.as_slice()[from as usize * width..to as usize * width];
        let start = (from - rows) as usize * width;
        out.make_mut_slice()[start..start + kept.len()].copy_from_slice(kept);
    }
    out
}

struct Workspace {
    ui: slint::Weak<MainWindow>,
    state: RefCell<Session>,
    /// The file of this window's tabs and drafts, held while the window is open.
    slot: Option<slots::Slot>,
    /// Windows is being turned off: nothing is asked, the drafts wait for the next start.
    ending: Cell<bool>,
    settings: Option<PathBuf>,
    /// The tab carried out of the header, or the window carried by its only tab.
    carried: RefCell<Option<carry::Carrier>>,
    carry_watch: Timer,
    roll_timer: Timer,
    torn_timer: Timer,
    tab_model: Rc<VecModel<Tab>>,
    toc: RefCell<Vec<ContentsItem>>,
    /// The lines of the headings in `toc`.
    toc_lines: RefCell<Vec<usize>>,
    /// The heading the user went to and the scroll it gave: near the end of the text it can't come to the top.
    picked: Cell<Option<(usize, f32)>>,
    save_timer: Timer,
    highlight_timer: Timer,
    highlighter: Highlighter,
    editor: RefCell<Editor>,
    caret_moves: Cell<i32>,
    watch: RefCell<Option<(PathBuf, source_watch::Watch)>>,
    external_timer: Timer,
    reload_timer: Timer,
    edit_generation: Cell<u64>,
    /// The scroll of the window, logical pixels: its echo is not a scroll of the user; and the one of the picture.
    shown_scroll: Cell<f32>,
    drawn_scroll: Cell<f32>,
    /// The tabs closed since the start and where they stood, the last one at the end.
    closed: RefCell<Vec<(usize, Document)>>,
    search: RefCell<Search>,
    counter: Counter,
    count_timer: Timer,
    /// Words of the text of this tab after this edit: counted once.
    words: Cell<(u64, usize, usize)>,
    /// The picture of the text; while a new theme spreads, also the one in the old colors.
    page: RefCell<SharedPixelBuffer<Rgba8Pixel>>,
    leaving: RefCell<Option<SharedPixelBuffer<Rgba8Pixel>>>,
    /// The number of the change of the theme `leaving` is of.
    spread: Cell<i32>,
    spread_timer: Timer,
}

impl Workspace {
    /// Works with the editor. If it fails on this text inside (a file it can't lay out), the app stays open: the text is
    /// shown plain instead, and the edits are kept.
    fn guard<R>(&self, work: impl FnOnce(&mut Editor) -> R) -> Option<R> {
        let work = std::panic::AssertUnwindSafe(|| work(&mut self.editor.borrow_mut()));
        if let Ok(result) = std::panic::catch_unwind(work) {
            return Some(result);
        }
        let selection = self.editor.borrow().selection();
        self.editor.replace(Editor::new());
        self.style();
        {
            let state = self.state.borrow();
            let doc = state.active();
            self.editor.borrow_mut().load(doc.text.clone(), Look::Plain, View::Edit, doc.readonly, None, selection);
        }
        if let Some(window) = self.ui.upgrade() {
            self.editor.borrow_mut().set_viewport(window.get_editor_width(), window.get_editor_height());
        }
        self.note("Не удалось оформить этот файл. Он показан простым текстом");
        None
    }

    /// The editor's look from the theme and the settings.
    fn style(&self) {
        let Some(window) = self.ui.upgrade() else { return };
        let theme = window.global::<Theme>();
        let palette = theme.get_color();
        let style = editor::Style {
            family: theme.get_font_family().to_string(),
            size: theme.get_font_size() * window.get_zoom(),
            unit: theme.get_unit(),
            scale: window.window().scale_factor(),
            wrap: window.get_wrap(),
            numbers: window.get_numbers(),
            left: window.get_side_room(),
            head: window.get_head_room(),
            foot: window.get_status_room(),
            colors: editor::Colors {
                text: rgba(palette.text),
                muted: rgba(palette.text_muted),
                accent: rgba(theme.get_accent()),
                accent_text: rgba(theme.get_accent_text()),
                surface: rgba(palette.surface),
                surface_active: rgba(palette.surface_active),
                border: rgba(palette.border),
                dark: theme.get_dark(),
            },
        };
        self.editor.borrow_mut().set_style(style);
    }

    /// Puts the active tab into the editor.
    fn load(&self) {
        let Some(window) = self.ui.upgrade() else { return };
        let mut state = self.state.borrow_mut();
        let doc = state.active_mut();
        let history = std::mem::take(&mut doc.history);
        let (look, view, language) = doc.presentation();
        let (text, readonly, selection, place, dashes) = (doc.text.clone(), doc.readonly, doc.selection, doc.place, doc.format() >= 0);
        drop(state);
        let (width, height) = (window.get_editor_width(), window.get_editor_height());
        self.leaving.take();
        self.guard(|editor| {
            editor.load(text, look, view, readonly, language, selection);
            editor.set_history(history);
            editor.set_dashes(dashes);
        });
        self.style();
        self.guard(|editor| {
            editor.set_viewport(width, height);
            if let Some(place) = place {
                editor.set_place(place);
            }
        });
        self.sync();
        self.recolor(true);
        self.paint();
        self.search.borrow_mut().from = selection.0.min(selection.1);
        self.count_matches();
    }

    /// The window's view of the active tab: its kind, mode, tabs, status.
    fn sync(&self) {
        let Some(window) = self.ui.upgrade() else { return };
        let state = self.state.borrow();
        let doc = state.active();
        window.set_kind(doc.kind());
        window.set_locked(doc.readonly);
        window.set_mode(doc.mode_index());
        window.set_active(state.active as i32);
        drop(state);
        self.tabs();
        self.outline();
    }

    fn tabs(&self) {
        let Some(window) = self.ui.upgrade() else { return };
        // Only what changed: the pills stay the same elements while a text is typed.
        let model = &self.tab_model;
        let tabs = &self.state.borrow().tabs;
        for (index, doc) in tabs.iter().enumerate() {
            let tab = Tab { label: doc.name().into(), index: index as i32, dirty: doc.changed(), format: doc.format(), saved: doc.path.is_some() };
            match model.row_data(index) {
                Some(old) if old == tab => {}
                Some(_) => model.set_row_data(index, tab),
                None => model.push(tab),
            }
        }
        while model.row_count() > tabs.len() {
            model.remove(model.row_count() - 1);
        }
        window.set_tabs(model.clone().into());
    }

    /// The headings beside a Markdown text.
    fn outline(&self) {
        let Some(window) = self.ui.upgrade() else { return };
        let headings = self.guard(|editor| editor.headings()).unwrap_or_default();
        let highest = headings.iter().map(|h| h.level).min().unwrap_or(1);
        let items: Vec<ContentsItem> =
            headings.iter().map(|h| ContentsItem { title: h.title.as_str().into(), level: (h.level - highest) as i32 }).collect();
        self.toc_lines.replace(headings.iter().map(|h| h.line).collect());
        if *self.toc.borrow() != items {
            window.set_toc(Rc::new(VecModel::from(items.clone())).into());
            self.toc.replace(items);
        }
        self.current_section();
    }

    /// Goes to the heading number `index`.
    fn show_section(&self, index: usize) {
        let Some(line) = self.toc_lines.borrow().get(index).copied() else { return };
        self.guard(|editor| editor.show_line(line));
        self.paint();
        self.picked.set(Some((line, self.shown_scroll.get())));
        self.current_section();
    }

    fn current_section(&self) {
        let Some(window) = self.ui.upgrade() else { return };
        let picked = self.picked.get().filter(|&(_, scroll)| (scroll - self.shown_scroll.get()).abs() < 0.5);
        let top = picked.map_or_else(|| self.editor.borrow().top_line() + 1, |(line, _)| line);
        let current = self.toc_lines.borrow().iter().rposition(|&line| line <= top).map_or(-1, |i| i as i32);
        window.set_toc_current(current);
    }

    /// The corner line: where the cursor is, the encoding, the line ends, words of Markdown.
    fn status(&self) {
        let Some(window) = self.ui.upgrade() else { return };
        let state = self.state.borrow();
        let doc = state.active();
        let (line, col) = self.editor.borrow().position();
        window.set_status_place(format!("{line}:{col}").into());
        window.set_status_encoding(doc.encoding.label().into());
        window.set_status_ending(doc.ending.label().into());
        let words = if doc.markdown() {
            let (edit, length, mut count) = self.words.get();
            if (edit, length) != (self.edit_generation.get(), doc.text.len()) {
                count = doc.text.split_whitespace().count();
                self.words.set((self.edit_generation.get(), doc.text.len(), count));
            }
            format!("слов: {count}")
        } else {
            String::new()
        };
        window.set_status_words(words.into());
    }

    /// Draws the text and puts the picture, the caret and the scroll on the window.
    fn paint(&self) {
        let Some(window) = self.ui.upgrade() else { return };
        let Some(rendered) = self.guard(Editor::render).or_else(|| self.guard(Editor::render)) else { return };
        let rows = ((rendered.scroll - self.drawn_scroll.replace(rendered.scroll)) * window.window().scale_factor()).round() as i32;
        let same = |old: &SharedPixelBuffer<Rgba8Pixel>| (old.width(), old.height()) == (rendered.picture.width(), rendered.picture.height());
        let leaving = self.leaving.take().filter(same);
        self.leaving.replace(leaving.map(|old| if rows == 0 { old } else { moved(&old, &rendered.picture, rows) }));
        self.page.replace(rendered.picture);
        self.show_page();
        window.set_page_height(rendered.content_height);
        // Only what the editor did itself: told of its own scroll back, a moving wheel would be stopped at every step.
        if (rendered.scroll - self.shown_scroll.get()).abs() > 0.01 {
            self.shown_scroll.set(rendered.scroll);
            window.invoke_scroll_text(rendered.scroll);
        }
        window.set_text_hold(self.editor.borrow().block_hold() as i32);
        match rendered.caret {
            Some((x, y, h)) => {
                let moved = (window.get_caret_x(), window.get_caret_y()) != (x, y);
                window.set_caret_x(x);
                window.set_caret_y(y);
                window.set_caret_height(h);
                window.set_caret_shown(true);
                if moved {
                    self.caret_moves.set(self.caret_moves.get().wrapping_add(1));
                    window.set_caret_moved(self.caret_moves.get());
                }
            }
            None => window.set_caret_shown(false),
        }
        self.tell_caret();
        self.current_section();
        self.status();
    }

    /// The wheel was pressed at (`x`, `y`) of the text's picture: the text goes with the mouse until it is over.
    fn roll(self: &Rc<Self>, x: f32, y: f32) {
        let mut reader = reader::Reader::start();
        let mut last = std::time::Instant::now();
        let weak = Rc::downgrade(self);
        self.roll_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            let Some(workspace) = weak.upgrade() else { return };
            let Some(window) = workspace.ui.upgrade() else { return };
            // The moments are not even: a picture takes its time.
            let seconds = std::mem::replace(&mut last, std::time::Instant::now()).elapsed().as_secs_f32().min(0.05);
            let scale = window.window().scale_factor();
            let step = if window.get_rolling() { reader.step(seconds, scale) } else { None };
            let Some((right, down)) = step else {
                window.set_rolling(false);
                workspace.roll_timer.stop();
                return;
            };
            if down != 0.0 {
                let to = (workspace.shown_scroll.get() + down / scale).max(0.0);
                workspace.guard(|editor| editor.set_scroll(to));
            }
            let across = right != 0.0 && workspace.guard(|editor| editor.scroll_sideways(x, y, -right / scale)).unwrap_or_default();
            if down != 0.0 || across {
                workspace.paint();
            }
        });
    }

    fn show_page(&self) {
        let Some(window) = self.ui.upgrade() else { return };
        let page = self.page.borrow();
        let picture = match (&*self.leaving.borrow(), Front::of(&window.global::<Theme>())) {
            (Some(old), Some(front)) => blend(&front, old, &page, window.get_page_x(), window.get_page_y(), 1.0 / window.window().scale_factor()),
            _ => page.clone(),
        };
        window.set_page(Image::from_rgba8_premultiplied(picture));
    }

    /// Windows opens its clipboard and emoji panels at the caret: it is told where the text's one is.
    fn tell_caret(&self) {
        let Some(window) = self.ui.upgrade() else { return };
        let place = window.get_typing().then(|| (window.get_page_x() + window.get_caret_x(), window.get_page_y() + window.get_caret_y(), window.get_caret_height()));
        silentium::window::set_own_caret(window.window(), place);
    }

    /// The theme, the zoom or a setting of the text changed. A new theme comes to the text as to everything else: it
    /// is drawn in both colors until the front has gone over it.
    fn restyle(self: &Rc<Self>) {
        let Some(window) = self.ui.upgrade() else { return };
        // Several properties change with a theme, each one leads here: the old picture is taken at the first.
        let spread = window.global::<Theme>().get_switches();
        if Front::of(&window.global::<Theme>()).is_some() && self.spread.replace(spread) != spread {
            self.leaving.replace(Some(self.page.borrow().clone()));
            let weak = Rc::downgrade(self);
            self.spread_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
                let Some(workspace) = weak.upgrade() else { return };
                let Some(window) = workspace.ui.upgrade() else { return };
                if Front::of(&window.global::<Theme>()).is_none() {
                    workspace.leaving.take();
                    workspace.spread_timer.stop();
                } else if workspace.leaving.borrow().is_none() {
                    return;
                }
                workspace.show_page();
            });
        }
        self.style();
        self.recolor(true);
        self.paint();
    }

    /// Asks for colors of the code; `now`: without waiting for more typing.
    fn recolor(&self, now: bool) {
        let Some(window) = self.ui.upgrade() else { return };
        let state = self.state.borrow();
        let doc = state.active();
        let (_, _, language) = doc.presentation();
        let Some(language) = language else {
            self.highlighter.invalidate();
            return;
        };
        if doc.text.bytes().filter(|&b| b == b'\n').count() > HIGHLIGHT_LIMIT {
            self.highlighter.invalidate();
            return;
        }
        if now {
            self.highlighter.show(&doc.text, language, window.global::<Theme>().get_dark());
        }
    }

    fn recolor_later(self: &Rc<Self>) {
        self.highlighter.invalidate();
        let weak = Rc::downgrade(self);
        self.highlight_timer.start(TimerMode::SingleShot, Duration::from_millis(150), move || {
            if let Some(workspace) = weak.upgrade() {
                workspace.recolor(true);
            }
        });
    }

    /// Remembers in the active tab where the cursor is and what is on screen.
    fn leave(&self) {
        let editor = self.editor.borrow();
        let mut state = self.state.borrow_mut();
        let doc = state.active_mut();
        doc.selection = editor.selection();
        doc.place = Some(editor.place());
    }

    /// Another tab is about to come into the editor: this one keeps its history itself.
    fn stow(&self) {
        self.leave();
        let history = self.editor.borrow_mut().take_history();
        self.state.borrow_mut().active_mut().history = history;
    }

    fn persist(&self) -> io::Result<()> {
        if let Some(slot) = &self.slot {
            self.leave();
            self.state.borrow().write(&slot.path)?;
        }
        Ok(())
    }

    fn deferred_save(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.save_timer.start(TimerMode::SingleShot, Duration::from_secs(1), move || {
            if let Some(workspace) = weak.upgrade()
                && let Err(error) = workspace.persist()
            {
                workspace.note(&format!("Не удалось сохранить черновик: {error}"));
            }
        });
    }

    fn switch(self: &Rc<Self>, index: usize) {
        if index >= self.state.borrow().tabs.len() {
            return;
        }
        self.stow();
        self.state.borrow_mut().active = index;
        self.shown();
    }

    /// Another tab became the active one.
    fn shown(self: &Rc<Self>) {
        if let Some(window) = self.ui.upgrade() {
            let state = self.state.borrow();
            let doc = state.active();
            if doc.readonly {
                toast(&window, "Большой файл: показан первый мегабайт, только чтение");
            } else if doc.large {
                toast(&window, "Большой файл: оформление выключено");
            }
        }
        self.load();
        self.watch_current();
        self.deferred_save();
    }

    /// A tab comes to the place `index` and is shown; the only one makes room for it when it is blank.
    fn insert(self: &Rc<Self>, index: usize, doc: Document) {
        self.stow();
        {
            let mut state = self.state.borrow_mut();
            if state.tabs.len() == 1 && state.active().blank() {
                state.tabs.clear();
            }
            let index = index.min(state.tabs.len());
            state.tabs.insert(index, doc);
            state.active = index;
        }
        self.shown();
    }

    /// Takes the tab `index` out; the one beside it is shown.
    fn remove(self: &Rc<Self>, index: usize) -> Document {
        self.stow();
        let doc = {
            let mut state = self.state.borrow_mut();
            let doc = state.tabs.remove(index);
            if index < state.active {
                state.active -= 1;
            }
            state.settle();
            doc
        };
        self.load();
        self.watch_current();
        self.deferred_save();
        doc
    }

    /// Opens the file in a tab, or shows the tab it has already, in whichever window that is. `true`: it is in this one.
    fn open_path(self: &Rc<Self>, path: PathBuf) -> bool {
        let path = std::path::absolute(&path).unwrap_or(path);
        let open = self.state.borrow().find(Some(&path));
        if let Some(index) = open {
            self.switch(index);
            return true;
        }
        if self.shown_elsewhere(&path) {
            return false;
        }
        match Document::open(path) {
            Ok(doc) => self.insert(usize::MAX, doc),
            Err(error) => {
                self.note(&format!("Не удалось открыть: {error}"));
                return false;
            }
        }
        true
    }

    /// The folder of the notebook as its windows know each other by it.
    fn notebook(&self) -> Option<usize> {
        self.settings.as_deref().and_then(Path::parent).map(handoff::key)
    }

    /// Another window has a tab with this file and comes to the front with it.
    fn shown_elsewhere(&self, path: &Path) -> bool {
        let own = self.ui.upgrade().and_then(|window| silentium::window::hwnd(window.window()));
        self.notebook().is_some_and(|notebook| handoff::show(path, notebook, own))
    }

    /// The tab with this file, for another window that was asked for it.
    fn show_file(self: &Rc<Self>, path: &Path) {
        let open = self.state.borrow().find(Some(path));
        if let Some(index) = open {
            self.clear_view();
            self.switch(index);
            self.to_front();
        }
    }

    /// Files another program of ours was started with: the window comes to the front with them.
    fn take_files(self: &Rc<Self>, paths: Vec<PathBuf>) {
        self.clear_view();
        for path in paths {
            self.open_path(path);
        }
        self.to_front();
    }

    /// A tab is to be seen: the settings go, and a question about the tab that was here with them.
    fn clear_view(&self) {
        if let Some(window) = self.ui.upgrade() {
            window.set_settings_shown(false);
            window.set_confirm_close(false);
        }
    }

    fn to_front(&self) {
        let Some(window) = self.ui.upgrade() else { return };
        window.window().set_minimized(false);
        if let Some(hwnd) = silentium::window::hwnd(window.window()) {
            // SAFETY: our own window.
            let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd) };
        }
    }

    /// Ctrl+T: the tab closed last, where it stood and as it was, what wasn't saved in it included.
    fn reopen(self: &Rc<Self>) {
        let Some((index, mut doc)) = self.closed.borrow_mut().pop() else {
            self.note("Закрытых вкладок нет");
            return;
        };
        let open = self.state.borrow().find(doc.path.as_deref());
        if let Some(open) = open {
            self.switch(open);
            return;
        }
        if let Some(path) = doc.path.clone().filter(|_| !doc.changed()) {
            if self.shown_elsewhere(&path) {
                return;
            }
            match Document::open(path) {
                Ok(fresh) => doc.refresh(fresh),
                // The file is gone: what was in the tab is all that is left of it.
                Err(_) => doc.dirty = true,
            }
        }
        self.insert(index, doc);
    }

    /// A tab dragged to another place.
    fn move_tab(self: &Rc<Self>, from: usize, to: usize) {
        {
            let mut state = self.state.borrow_mut();
            let last = state.tabs.len() - 1;
            if from > last || from == to.min(last) {
                return;
            }
            let to = to.min(last);
            let doc = state.tabs.remove(from);
            state.tabs.insert(to, doc);
            state.active = match state.active {
                active if active == from => to,
                active if from < active && active <= to => active - 1,
                active if to <= active && active < from => active + 1,
                active => active,
            };
            if let Some(window) = self.ui.upgrade() {
                window.set_active(state.active as i32);
            }
        }
        self.tabs();
        self.deferred_save();
    }

    // ---- A tab carried out of the header ----

    /// `area`: the tab in the window, left, top, width, height; `grip`: where in it the mouse is. Logical pixels.
    fn lift_tab(self: &Rc<Self>, area: [f32; 4], grip: (f32, f32)) {
        let Some(window) = self.ui.upgrade() else { return };
        let (Some(hwnd), Some(notebook)) = (silentium::window::hwnd(window.window()), self.notebook()) else { return };
        let scale = window.window().scale_factor();
        let pixels = |value: f32| (value * scale).round() as i32;
        let hold = (pixels(window.get_tabs_x() + grip.0), pixels(area[1] + grip.1));
        let theme = window.global::<Theme>();
        let size = torn_size(&window);
        // Windows 11 rounds the corners of windows by eight.
        let (margin, radius) = if theme.get_own_corners() { (theme.get_shadow_margin(), theme.get_radius()) } else { (0.0, 8.0) };
        let accent = theme.get_accent();
        let outline = carry::Outline {
            width: size.0 as i32,
            height: size.1 as i32,
            margin: pixels(margin),
            radius: radius * scale,
            stroke: 2.0 * scale,
            color: [accent.red(), accent.green(), accent.blue()],
        };
        let (header, width) = (pixels(theme.get_header_height()), area[2].round() as usize);
        let load = carry::Load::Tab(hold, &outline);
        self.carried.replace(carry::Carrier::lift(hwnd, notebook, header, width, area.map(pixels), (pixels(grip.0), pixels(grip.1)), load));
        // Something may take the mouse from the window, and it would never hear that the tab is let go: it looks itself.
        let (owner, up) = (Rc::downgrade(self), Cell::new(0));
        self.carry_watch.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            let Some(workspace) = owner.upgrade() else { return };
            if workspace.carried.borrow().is_none() {
                workspace.carry_watch.stop();
            } else if carry::held() {
                up.set(0);
                if let Some(carrier) = &*workspace.carried.borrow() {
                    carrier.follow();
                }
            } else if up.replace(up.get() + 1) == 2 {
                // The usual word of it would have come by now.
                if let Some(window) = workspace.ui.upgrade() {
                    window.invoke_drop_tab();
                }
            }
        });
    }

    /// The only tab was taken: Windows moves the window with it, as by its header.
    fn drag_window(&self, area: [f32; 4], grip: (f32, f32)) {
        let Some(window) = self.ui.upgrade() else { return };
        if let (Some(hwnd), Some(notebook)) = (silentium::window::hwnd(window.window()), self.notebook()) {
            let scale = window.window().scale_factor();
            let pixels = |value: f32| (value * scale).round() as i32;
            let (header, width) = (pixels(window.global::<Theme>().get_header_height()), area[2].round() as usize);
            let load = carry::Load::Window;
            self.carried.replace(carry::Carrier::lift(hwnd, notebook, header, width, area.map(pixels), (pixels(grip.0), pixels(grip.1)), load));
        }
        window.window().with_winit_window(|window| drop(window.drag_window()));
    }

    /// The window goes with the mouse, or has been let go: over the header of another one its tab goes there.
    fn window_moved(self: &Rc<Self>, step: carry::Move) {
        match step {
            carry::Move::Goes => {
                if let Some(carrier) = &*self.carried.borrow() {
                    carrier.follow();
                }
            }
            carry::Move::Undone => drop(self.carried.take()),
            carry::Move::LetGo => {
                let Some(carrier) = self.carried.take() else { return };
                if carrier.target().is_some() {
                    self.carried.replace(Some(carrier));
                    // Windows is still finishing the move.
                    let workspace = self.clone();
                    Timer::single_shot(Duration::ZERO, move || {
                        if workspace.drop_tab(0) {
                            workspace.end();
                        }
                    });
                }
            }
        }
    }

    /// The tab as it goes to another window, with its history.
    fn packed(&self, index: usize, window: (i32, i32, u32, u32)) -> serde_json::Result<Vec<u8>> {
        self.leave();
        let mut state = self.state.borrow_mut();
        let active = index == state.active;
        let doc = &mut state.tabs[index];
        let mut tab = std::mem::take(doc);
        let history = if active { self.editor.borrow().history().clone() } else { std::mem::take(&mut tab.history) };
        let carried = Carried { tab, history, window };
        let bytes = serde_json::to_vec(&carried);
        *doc = carried.tab();
        bytes
    }

    /// The tab is let go: over the header of another window it goes there, elsewhere it gets a window of its own.
    /// `true`: another window has taken it.
    fn drop_tab(self: &Rc<Self>, index: usize) -> bool {
        let Some(carrier) = self.carried.take() else { return false };
        let corner = carrier.corner();
        let Some(target) = carrier.target() else {
            drop(carrier);
            self.tear_off(index, corner);
            return false;
        };
        // The other window marks the place until the tab is there.
        let taken = self.packed(index, Default::default()).is_ok_and(|tab| handoff::send_tab(target, &tab));
        if taken {
            // The window that was in the hand goes before it could be seen again.
            if self.state.borrow().tabs.len() == 1
                && let Some(window) = self.ui.upgrade()
            {
                let _ = window.hide();
            }
            carrier.given();
            self.remove(index);
        } else {
            drop(carrier);
            self.note("Этот файл уже открыт в том окне, и там тоже есть правки");
        }
        taken
    }

    /// The tab goes to a new window: another program of ours, which reads it from a file and deletes the file when the
    /// tab is safe there.
    fn tear_off(self: &Rc<Self>, index: usize, (x, y): (i32, i32)) {
        let (Some(window), Some(slot)) = (self.ui.upgrade(), &self.slot) else { return };
        let (width, height) = torn_size(&window);
        let path = slot.path.with_file_name(format!("carried-{}.json", std::process::id()));
        let started = self.packed(index, (x, y, width, height)).map_err(io::Error::other).and_then(|bytes| {
            silentium::files::atomic_write(&path, &bytes)?;
            std::process::Command::new(std::env::current_exe()?).arg(Carried::OPTION).arg(&path).spawn()
        });
        let mut program = match started {
            Ok(program) => program,
            Err(error) => {
                let _ = std::fs::remove_file(&path);
                self.note(&format!("Не удалось открыть новое окно: {error}"));
                return;
            }
        };
        let tab = Cell::new(Some(self.remove(index)));
        let weak = Rc::downgrade(self);
        let since = std::time::Instant::now();
        self.torn_timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            let Some(workspace) = weak.upgrade() else { return };
            if !path.exists() {
                workspace.torn_timer.stop();
            } else if program.try_wait().is_ok_and(|end| end.is_some()) || since.elapsed() > Duration::from_secs(20) {
                // It didn't open: the tab comes back.
                let _ = program.kill();
                let _ = std::fs::remove_file(&path);
                if let Some(tab) = tab.take() {
                    workspace.insert(index, tab);
                }
                workspace.note("Не удалось открыть новое окно");
                workspace.torn_timer.stop();
            }
        });
    }

    /// A tab from another window was let go over the header. `false`: it stays there, both windows have edits of one file.
    fn take_tab(self: &Rc<Self>, bytes: &[u8]) -> bool {
        let (Ok(carried), Ok(state)) = (serde_json::from_slice::<Carried>(bytes), self.state.try_borrow()) else { return false };
        let doc = carried.tab();
        if doc.changed() && state.find(doc.path.as_deref()).is_some_and(|open| state.tabs[open].changed()) {
            return false;
        }
        drop(state);
        let Some(window) = self.ui.upgrade() else { return false };
        let at = window.get_guest_at().max(0) as usize;
        let workspace = self.clone();
        Timer::single_shot(Duration::ZERO, move || {
            // The tab stands at once where the room for it was.
            window.set_guest_sliding(false);
            window.set_guest_shown(false);
            workspace.clear_view();
            let open = workspace.state.borrow().find(doc.path.as_deref());
            match open {
                Some(open) if doc.changed() => {
                    workspace.stow();
                    let mut state = workspace.state.borrow_mut();
                    state.tabs[open] = doc;
                    state.active = open;
                    drop(state);
                    workspace.shown();
                }
                Some(open) => workspace.switch(open),
                None => workspace.insert(at, doc),
            }
            workspace.to_front();
        });
        true
    }

    /// The window goes: nothing is left in it.
    fn end(&self) {
        self.forget_tabs();
        if let Some(window) = self.ui.upgrade() {
            let _ = window.hide();
        }
    }

    // ---- Links ----

    /// Ctrl + click on a link: an address opens in the browser, a text beside this file in a tab, a section of this text
    /// is scrolled to. Nothing is ever started from a text: a program is only shown in its folder.
    fn follow(self: &Rc<Self>, address: &str) {
        let lower = address.to_ascii_lowercase();
        if ["http://", "https://", "mailto:"].iter().any(|scheme| lower.starts_with(scheme)) {
            if !open_outside(address.as_ref()) {
                self.note("Не удалось открыть ссылку");
            }
            return;
        }
        let (file, section) = address.split_once('#').map_or((address, None), |(file, section)| (file, Some(decoded(section))));
        if !file.is_empty() {
            let file = decoded(file.strip_prefix("file:///").unwrap_or(file));
            let folder = self.state.borrow().active().path.as_deref().and_then(Path::parent).map(Path::to_path_buf);
            let path = std::path::absolute(folder.unwrap_or_default().join(&file)).unwrap_or_else(|_| file.clone().into());
            let extension = path.extension().map(|ext| ext.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            if !path.exists() {
                self.note(&format!("Нет такого файла: {file}"));
                return;
            }
            if path.is_dir() || VIEWED.contains(&extension.as_str()) {
                open_outside(path.as_os_str());
                return;
            }
            if format_of(&path) < 0 && text::languages::token(&extension).is_none() {
                show_in_folder(&path);
                return;
            }
            if !self.open_path(path) {
                return;
            }
        }
        if let Some(section) = section {
            let wanted = anchor(&section);
            let found = self.toc.borrow().iter().position(|item| anchor(&item.title) == wanted);
            match found {
                Some(index) => self.show_section(index),
                None => self.note(&format!("Нет такого раздела: {section}")),
            }
        }
    }

    fn note(&self, message: &str) {
        if let Some(window) = self.ui.upgrade() {
            toast(&window, message);
        }
    }

    // ---- The editor ----

    /// The editor changed the text: the document follows, the rest catches up.
    fn edited(self: &Rc<Self>) {
        let edits = self.editor.borrow_mut().take_edits();
        if edits.is_empty() {
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            let doc = state.active_mut();
            for (range, with) in edits {
                if range.end <= doc.text.len() {
                    doc.text.replace_range(range, &with);
                }
            }
            doc.dirty = true;
        }
        self.edit_generation.set(self.edit_generation.get().wrapping_add(1));
        self.tabs();
        self.outline();
        self.recolor_later();
        self.deferred_save();
        if self.search.borrow().finder.is_some() {
            let weak = Rc::downgrade(self);
            self.count_timer.start(TimerMode::SingleShot, Duration::from_millis(200), move || {
                if let Some(workspace) = weak.upgrade() {
                    workspace.count_matches();
                }
            });
        }
    }

    fn key(self: &Rc<Self>, text: &str, control: bool, shift: bool, alt: bool) -> bool {
        let outcome = self.guard(|editor| editor.key(text, control, shift, alt)).unwrap_or(editor::Outcome { handled: true, edited: true });
        if outcome.edited {
            self.edited();
        }
        if outcome.handled {
            self.paint();
        }
        outcome.handled
    }

    fn press(self: &Rc<Self>, x: f32, y: f32, shift: bool, control: bool, carry: bool) {
        if control && let Some(address) = self.guard(|editor| editor.link_at(x, y)).flatten() {
            self.follow(&address);
            return;
        }
        let outcome = self.guard(|editor| editor.press(x, y, shift, carry)).unwrap_or_default();
        if outcome.edited {
            self.edited();
        }
        self.paint();
    }

    // ---- Files changed outside ----

    fn watch_current(self: &Rc<Self>) {
        let Some(window) = self.ui.upgrade() else { return };
        window.set_external_change(false);
        let path = self.state.borrow().active().path.clone();
        let directory = path.as_deref().and_then(Path::parent).filter(|path| !path.as_os_str().is_empty()).map(Path::to_path_buf);
        let mut current = self.watch.borrow_mut();
        if current.as_ref().map(|(dir, _)| dir) != directory.as_ref() {
            *current = directory.and_then(|directory| {
                let weak = self.ui.clone();
                let watch = source_watch::Watch::file_writes(directory.clone(), move |_| {
                    let _ = weak.upgrade_in_event_loop(|window| window.invoke_external_seen());
                })
                .ok()?;
                Some((directory, watch))
            });
        }
        drop(current);
        self.schedule_reload();
    }

    fn schedule_reload(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.external_timer.start(TimerMode::SingleShot, Duration::from_millis(150), move || {
            if let Some(workspace) = weak.upgrade() {
                workspace.reload_external(false);
            }
        });
    }

    fn reload_external(self: &Rc<Self>, confirmed: bool) {
        let Some(window) = self.ui.upgrade() else { return };
        let (path, old_stamp, dirty) = {
            let state = self.state.borrow();
            let doc = state.active();
            let Some(path) = doc.path.clone() else { return };
            (path, doc.stamp(), doc.dirty)
        };
        let stamp = disk_stamp(&path);
        if !confirmed && stamp == old_stamp {
            return;
        }
        if !confirmed && (dirty || stamp.is_none()) {
            window.set_external_change(true);
            return;
        }
        let path_to_read = path.clone();
        let revision = self.edit_generation.get();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(Document::open(path_to_read));
        });
        let weak = Rc::downgrade(self);
        self.reload_timer.start(TimerMode::Repeated, Duration::from_millis(80), move || {
            let Some(workspace) = weak.upgrade() else { return };
            let result = match receive.try_recv() {
                Ok(result) => result,
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(io::Error::other("Обновление прервано")),
            };
            workspace.reload_timer.stop();
            let Some(window) = workspace.ui.upgrade() else { return };
            let mut state = workspace.state.borrow_mut();
            let current = state.active_mut();
            if current.path.as_ref() != Some(&path) || current.stamp() != old_stamp {
                return;
            }
            if current.dirty && (!confirmed || workspace.edit_generation.get() != revision) {
                window.set_external_change(true);
                return;
            }
            match result {
                Ok(mut changed) => {
                    changed.mode = current.mode;
                    changed.selection = current.selection;
                    changed.place = current.place;
                    changed.convert = current.convert.take();
                    let text = changed.text.clone();
                    *current = changed;
                    drop(state);
                    workspace.guard(|editor| editor.reload(text));
                    workspace.sync();
                    workspace.recolor(true);
                    workspace.paint();
                    window.set_external_change(false);
                    workspace.deferred_save();
                }
                Err(error) => {
                    drop(state);
                    window.set_external_change(true);
                    workspace.note(&format!("Не удалось обновить: {error}"));
                }
            }
        });
    }

    fn keep_external_edits(self: &Rc<Self>) {
        let mut state = self.state.borrow_mut();
        let doc = state.active_mut();
        let stamp = doc.path.as_deref().and_then(disk_stamp);
        doc.stamp = stamp.map(|stamp| stamp.0);
        doc.file_size = stamp.map(|stamp| stamp.1);
        doc.dirty = true;
        drop(state);
        if let Some(window) = self.ui.upgrade() {
            window.set_external_change(false);
        }
        self.tabs();
        self.deferred_save();
    }

    fn save(self: &Rc<Self>, choose: bool) -> Result<(), Box<dyn std::error::Error>> {
        let Some(window) = self.ui.upgrade() else { return Ok(()) };
        let (path, suggested) = {
            let state = self.state.borrow();
            if state.active().readonly {
                return Err("Файл открыт только для чтения".into());
            }
            let doc = state.active();
            (doc.path.clone().filter(|_| !choose), doc.suggested())
        };
        // Another format: a new file beside the old one, which goes when the new one is whole.
        let (selected, old) = match path {
            Some(path) if suggested != path => (suggested, Some(path)),
            Some(path) => (path, None),
            None => {
                let Some(path) = silentium::file_dialog::save_as(window.window(), &suggested)? else { return Ok(()) };
                (path, None)
            }
        };
        {
            let mut state = self.state.borrow_mut();
            let doc = state.active_mut();
            if !choose && doc.path.as_deref().is_some_and(|path| disk_stamp(path) != doc.stamp()) {
                window.set_external_change(true);
                return Err("Файл изменён другой программой".into());
            }
            let bytes = encoding::encode(&doc.text, doc.encoding, doc.ending)?;
            if old.is_some() {
                silentium::files::atomic_create(&selected, &bytes).map_err(|error| match error.kind() {
                    io::ErrorKind::AlreadyExists => taken(&selected),
                    _ => error.to_string(),
                })?;
            } else {
                silentium::files::atomic_write(&selected, &bytes)?;
            }
            let stamp = disk_stamp(&selected);
            doc.stamp = stamp.map(|stamp| stamp.0);
            doc.file_size = stamp.map(|stamp| stamp.1);
            doc.path = Some(selected);
            doc.title = None;
            doc.convert = None;
            doc.dirty = false;
        }
        let left = old.and_then(|old| std::fs::remove_file(&old).err());
        // Saved under another kind of name («Без имени» as .md): shown as that kind.
        self.relook();
        self.watch_current();
        self.persist()?;
        self.note(&left.map_or("Сохранено".into(), |error| format!("Сохранено. Старый файл остался: {error}")));
        Ok(())
    }

    /// The active tab after its name changed: the look goes by the extension, the text and the undo history stay.
    fn relook(&self) {
        let ((look, view, language), dashes) = {
            let state = self.state.borrow();
            (state.active().presentation(), state.active().format() >= 0)
        };
        self.guard(|editor| {
            editor.set_look(look, view, language);
            editor.set_dashes(dashes);
        });
        self.sync();
        self.recolor(true);
        self.paint();
    }

    // ---- The name and the format of a tab ----

    fn rename(self: &Rc<Self>, index: usize, typed: &str) -> Result<(), String> {
        let name = {
            let state = self.state.borrow();
            let Some(doc) = state.tabs.get(index) else { return Ok(()) };
            let suggested = doc.suggested();
            let extension = suggested.extension().map(|ext| ext.to_string_lossy());
            names::typed(typed, extension.as_deref())?
        };
        self.set_name(index, name)
    }

    /// Text or Markdown: the tab is shown as the other one at once, the file on the disk changes when it is saved.
    fn set_format(self: &Rc<Self>, index: usize, markdown: bool) -> Result<(), String> {
        let extension = if markdown { "md" } else { "txt" };
        let (active, told) = {
            let mut state = self.state.borrow_mut();
            let active = state.active == index;
            let Some(doc) = state.tabs.get_mut(index).filter(|doc| doc.format() >= 0 && (doc.format() == 1) != markdown) else { return Ok(()) };
            if doc.readonly {
                return Err("Файл открыт только для чтения".into());
            }
            match &doc.path {
                // Back to what the file is.
                Some(path) if (format_of(path) == 1) == markdown => doc.convert = None,
                Some(path) => {
                    let target = path.with_extension(extension);
                    if target.exists() {
                        return Err(taken(&target));
                    }
                    doc.convert = Some(extension.into());
                }
                None => doc.title = Some(doc.suggested().with_extension(extension).to_string_lossy().into_owned()),
            }
            (active, doc.convert.is_some().then(|| format!("Сохраните (Ctrl+S), и файл станет «{}»", doc.name())))
        };
        if active {
            self.relook();
        } else {
            self.tabs();
        }
        if let Some(told) = told {
            self.note(&told);
        }
        self.deferred_save();
        Ok(())
    }

    /// Renames the tab, and its file on the disk when it has one. Never over another file.
    fn set_name(self: &Rc<Self>, index: usize, name: String) -> Result<(), String> {
        let mut state = self.state.borrow_mut();
        let active = state.active;
        let doc = &mut state.tabs[index];
        if name == doc.name() {
            return Ok(());
        }
        match &doc.path {
            Some(path) => {
                // A format waiting to be saved goes on waiting: the file gets only the name.
                let waits = doc.convert.as_deref().is_some_and(|convert| Path::new(&name).extension().is_some_and(|ext| ext.eq_ignore_ascii_case(convert)));
                let target = path.with_file_name(&name);
                let target = if waits { target.with_extension(path.extension().unwrap_or_default()) } else { target };
                if target != *path
                    && let Err(error) = silentium::files::publish_new(path, &target)
                {
                    return Err(match error.kind() {
                        io::ErrorKind::AlreadyExists => taken(&target),
                        _ if !path.exists() => "Файла больше нет на диске".into(),
                        _ => "Файл занят другой программой или нет прав".into(),
                    });
                }
                doc.path = Some(target);
                if !waits {
                    doc.convert = None;
                }
            }
            None => doc.title = Some(name),
        }
        drop(state);
        if index == active {
            self.relook();
            self.watch_current();
        } else {
            self.tabs();
        }
        // At once: the file is already under its new name.
        self.persist().map_err(|error| format!("Не удалось сохранить черновик: {error}"))
    }

    // ---- Closing ----

    fn ask_to_save(&self, whole_window: bool, names: &[String]) {
        const SHOWN: usize = 6;
        let Some(window) = self.ui.upgrade() else { return };
        let mut list = names.iter().take(SHOWN).cloned().collect::<Vec<_>>().join("\n");
        if names.len() > SHOWN {
            list.push_str(&format!("\nи ещё {}", names.len() - SHOWN));
        }
        window.set_confirm_window(whole_window);
        window.set_confirm_names(list.into());
        window.set_confirm_many(names.len() > 1);
        window.set_confirm_close(true);
    }

    /// What another window changed in the settings holds here too; how large the text is, each window has its own way.
    fn same_settings(&self) {
        if let (Some(window), Some(settings)) = (self.ui.upgrade(), Settings::read(self.settings.as_deref())) {
            window.set_wrap(settings.wrap);
            window.set_numbers(settings.numbers);
            window.set_keep_tabs(settings.keep_tabs);
            window.set_new_window(settings.new_window);
        }
    }

    /// The window is asked to close. `true`: it may, everything is saved, kept or there is nothing to save.
    fn close_window(&self) -> bool {
        let Some(window) = self.ui.upgrade() else { return true };
        self.same_settings();
        if self.ending.get() {
            let _ = self.persist();
            return true;
        }
        if window.get_keep_tabs() {
            return match self.persist() {
                Ok(()) => true,
                Err(error) => {
                    self.note(&format!("Не удалось сохранить черновики: {error}"));
                    false
                }
            };
        }
        let names: Vec<String> = self.state.borrow().tabs.iter().filter(|doc| doc.unsaved()).map(Document::name).collect();
        if names.is_empty() {
            self.forget_tabs();
            return true;
        }
        self.ask_to_save(true, &names);
        // Closed from the taskbar: the question must be seen.
        window.window().set_minimized(false);
        window.window().with_winit_window(|window| window.focus_window());
        false
    }

    /// The window closes with all its files: the next start opens empty.
    fn forget_tabs(&self) {
        self.save_timer.stop();
        if let Some(slot) = &self.slot {
            let _ = Session::default().write(&slot.path);
        }
    }

    /// Saves every changed tab, asking where for those without a file. `false`: one of them was not saved.
    fn save_all(self: &Rc<Self>) -> bool {
        loop {
            let (next, active) = {
                let state = self.state.borrow();
                (state.tabs.iter().position(Document::unsaved), state.active)
            };
            let Some(index) = next else { return true };
            if index != active {
                self.switch(index);
            }
            match self.save(false) {
                Ok(()) if self.state.borrow().active().unsaved() => return false,
                Ok(()) => {}
                Err(error) => {
                    self.note(&error.to_string());
                    return false;
                }
            }
        }
    }

    /// The answer to «save the changes?». `true`: the window may close.
    fn answer(self: &Rc<Self>, save: bool) -> bool {
        let Some(window) = self.ui.upgrade() else { return true };
        window.set_confirm_close(false);
        if window.get_confirm_window() {
            if save && !self.save_all() {
                return false;
            }
            self.forget_tabs();
            return true;
        }
        if save {
            if let Err(error) = self.save(false) {
                self.note(&error.to_string());
                return false;
            }
            if self.state.borrow().active().unsaved() {
                return false;
            }
        }
        self.close(true);
        false
    }

    /// Closes the active tab, and with the last one the window.
    fn close(self: &Rc<Self>, discard: bool) {
        let (active, last, unsaved) = {
            let state = self.state.borrow();
            let doc = state.active();
            (state.active, state.tabs.len() == 1, doc.unsaved().then(|| doc.name()))
        };
        if let Some(name) = unsaved.filter(|_| !discard) {
            self.ask_to_save(false, &[name]);
            return;
        }
        if last {
            self.end();
            return;
        }
        let doc = self.remove(active);
        if doc.path.is_some() || !doc.text.is_empty() {
            let mut closed = self.closed.borrow_mut();
            closed.push((active, doc));
            if closed.len() > CLOSED {
                closed.remove(0);
            }
        }
    }

    // ---- Search ----

    /// The words in the search field changed: every match on screen is marked, the nearest one is shown.
    fn look_for(self: &Rc<Self>, typed: &str) {
        let finder = if typed.is_empty() { None } else { matcher(typed) };
        let from = self.search.borrow().from;
        let found = finder.as_ref().and_then(|finder| self.match_after(finder, from));
        self.search.borrow_mut().finder = finder.clone();
        self.guard(|editor| {
            editor.set_finder(finder);
            match found {
                Some((start, end)) => editor.show_match(start, end),
                None if typed.is_empty() => editor.set_selection(from, from),
                None => {}
            }
        });
        self.count_matches();
        self.paint();
    }

    /// The match at `from` or after it; after the last one the text starts over.
    fn match_after(&self, finder: &regex::Regex, from: usize) -> Option<(usize, usize)> {
        let state = self.state.borrow();
        let text = &state.active().text;
        let from = text.ceil_char_boundary(from.min(text.len()));
        finder.find_at(text, from).or_else(|| finder.find(text)).map(|found| (found.start(), found.end()))
    }

    /// Enter in the field, F3: the next match, or the one before.
    fn next_match(self: &Rc<Self>, back: bool) {
        let Some(finder) = self.search.borrow().finder.clone() else { return };
        let (anchor, focus) = self.editor.borrow().selection();
        let found = if back {
            let before = anchor.min(focus);
            let state = self.state.borrow();
            let text = &state.active().text;
            let search = self.search.borrow();
            let start = match &search.starts {
                Some(starts) => starts[..starts.partition_point(|&start| start < before)].last().or(starts.last()).copied(),
                None => finder.find_iter(&text[..text.floor_char_boundary(before)]).last().map(|found| found.start()),
            };
            start.and_then(|start| finder.find_at(text, start)).map(|found| (found.start(), found.end()))
        } else {
            self.match_after(&finder, anchor.max(focus))
        };
        if let Some((start, end)) = found {
            self.guard(|editor| editor.show_match(start, end));
            self.search.borrow_mut().from = start;
            self.show_count();
            self.paint();
        }
    }

    fn search_opened(&self) {
        let (anchor, focus) = self.editor.borrow().selection();
        self.search.borrow_mut().from = anchor.min(focus);
    }

    fn search_closed(&self) {
        self.counter.start();
        *self.search.borrow_mut() = Search::default();
        self.guard(|editor| editor.set_finder(None));
        self.show_count();
        self.paint();
    }

    /// Counts the matches: at once in a short text, aside in a long one. What is on screen is marked without waiting.
    fn count_matches(&self) {
        let mut search = self.search.borrow_mut();
        search.starts = None;
        self.counter.start();
        if let Some(finder) = search.finder.clone() {
            let state = self.state.borrow();
            let text = &state.active().text;
            if text.len() <= COUNT_ASIDE {
                search.starts = Some(finder.find_iter(text).map(|found| found.start()).collect());
            } else {
                self.counter.count(self.ui.clone(), finder, text.clone());
            }
        }
        drop(search);
        self.show_count();
    }

    fn matches_counted(&self) {
        if let Some(starts) = self.counter.take() {
            self.search.borrow_mut().starts = Some(starts);
            self.show_count();
        }
    }

    /// «3 из 12» beside the words looked for.
    fn show_count(&self) {
        let Some(window) = self.ui.upgrade() else { return };
        let search = self.search.borrow();
        let (anchor, focus) = self.editor.borrow().selection();
        let text = match (&search.finder, &search.starts) {
            (None, _) => String::new(),
            (_, None) => "…".into(),
            (_, Some(starts)) => match starts.binary_search(&anchor.min(focus)) {
                Ok(index) => format!("{} из {}", index + 1, starts.len()),
                Err(_) => starts.len().to_string(),
            },
        };
        window.set_search_count(text.into());
    }

    fn replace_all(self: &Rc<Self>, pattern: &str, replacement: &str) {
        let Some(finder) = (!pattern.is_empty()).then(|| matcher(pattern)).flatten() else { return };
        let state = self.state.borrow();
        let doc = state.active();
        if doc.readonly {
            return;
        }
        let count = finder.find_iter(&doc.text).count();
        let output = finder.replace_all(&doc.text, regex::NoExpand(replacement)).into_owned();
        let differs = output != doc.text;
        drop(state);
        if differs {
            self.guard(|editor| editor.rewrite(&output));
            self.edited();
            self.count_matches();
            self.paint();
        }
        self.note(&format!("Заменено: {count}"));
    }
}

/// The words as they are typed, in capital letters or not.
fn matcher(typed: &str) -> Option<regex::Regex> {
    regex::RegexBuilder::new(&regex::escape(typed)).case_insensitive(true).size_limit(8 * 1024 * 1024).build().ok()
}

/// The size of a window a tab gets when it leaves this one, pixels.
fn torn_size(window: &MainWindow) -> (u32, u32) {
    let size = window.window().size();
    if window.window().is_maximized() { (size.width * 2 / 3, size.height * 2 / 3) } else { (size.width, size.height) }
}

fn taken(path: &Path) -> String {
    format!("В этой папке уже есть «{}»", path.file_name().unwrap_or_default().to_string_lossy())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Puts the app in Programs\Silentium (a download, `--install-dev`) or removes it (`--uninstall-self`).
    silentium::install_self::on_start(include_str!("../silentium.toml"));
    let mut args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let carried = Carried::read(&args);
    if args.first().is_some_and(|arg| arg == Path::new(Carried::OPTION)) {
        args.clear();
    }
    for path in &mut args {
        *path = std::path::absolute(&path).unwrap_or_else(|_| path.clone());
    }
    #[cfg(feature = "dev")]
    let snapshot = headless::from_env();
    #[cfg(not(feature = "dev"))]
    let snapshot: Option<()> = None;
    // A snapshot neither reads nor writes the session and settings of the real notebook.
    let data = silentium::apps::data_folder(APP_NAME).filter(|_| snapshot.is_none());
    // A check of closing and starting again names a folder of its own.
    #[cfg(feature = "dev")]
    let data = std::env::var_os("SCRIPTORA_DATA").map(PathBuf::from).or(data);
    let settings_path = data.as_ref().map(|dir| dir.join("settings.json"));
    let settings = Settings::load(settings_path.as_deref());
    let notebook = data.as_deref().map(handoff::key);
    // A file that has a tab somewhere is shown there. The others go to the window used last; without one this window is to
    // be it: programs started with more files wait until it is there.
    let mut turn = None;
    if !args.is_empty()
        && let Some(notebook) = notebook
    {
        turn = handoff::Turn::take(notebook).filter(|_| !settings.new_window);
        args.retain(|path| !handoff::show(path, notebook, None));
        if args.is_empty() || !settings.new_window && handoff::send(&args, notebook) {
            return Ok(());
        }
    }
    let (slot, left) = match &data {
        // The tab comes alone: what other windows left waits for a usual start.
        Some(dir) if carried.is_some() => {
            let empty = |path: &Path| std::fs::read(path).is_ok_and(|bytes| serde_json::from_slice::<Session>(&bytes).is_ok_and(|session| session.tabs.is_empty()));
            (slots::take_empty(&dir.join("session"), empty), Vec::new())
        }
        Some(dir) => slots::take(&dir.join("session")),
        None => (None, Vec::new()),
    };
    let mut session = Session::load(slot.as_ref().map(|slot| slot.path.as_path()));
    let mut place = None;
    if let (Some((carried, path)), Some(slot)) = (carried, &slot) {
        place = Some(carried.window);
        session.tabs = vec![carried.tab()];
        if session.write(&slot.path).is_ok() {
            let _ = std::fs::remove_file(path);
        }
    }
    if let Some(slot) = &slot {
        for other in left {
            session.adopt(Session::load(Some(&other.path)));
            if session.write(&slot.path).is_ok() {
                let _ = std::fs::remove_file(&other.path);
            }
        }
    }
    let window = MainWindow::new()?;
    let _look = app_theme::AppTheme::install(&window, APP_NAME, None, None);

    window.set_wrap(settings.wrap);
    window.set_numbers(settings.numbers);
    window.set_zoom(settings.zoom.clamp(0.6, 3.0));
    window.set_keep_tabs(settings.keep_tabs);
    window.set_new_window(settings.new_window);

    let workspace = Rc::new(Workspace {
        ui: window.as_weak(),
        state: RefCell::new(session),
        slot,
        ending: Cell::new(false),
        settings: settings_path.clone(),
        carried: RefCell::default(),
        carry_watch: Timer::default(),
        roll_timer: Timer::default(),
        torn_timer: Timer::default(),
        tab_model: Rc::default(),
        toc: RefCell::default(),
        toc_lines: RefCell::default(),
        picked: Cell::new(None),
        save_timer: Timer::default(),
        highlight_timer: Timer::default(),
        highlighter: Highlighter::spawn(window.as_weak()),
        editor: RefCell::new(Editor::new()),
        caret_moves: Cell::new(0),
        watch: RefCell::default(),
        external_timer: Timer::default(),
        reload_timer: Timer::default(),
        edit_generation: Cell::new(0),
        shown_scroll: Cell::new(0.0),
        drawn_scroll: Cell::new(0.0),
        closed: RefCell::default(),
        search: RefCell::default(),
        counter: Counter::default(),
        count_timer: Timer::default(),
        words: Cell::new((u64::MAX, 0, 0)),
        page: RefCell::new(SharedPixelBuffer::new(1, 1)),
        leaving: RefCell::default(),
        spread: Cell::new(0),
        spread_timer: Timer::default(),
    });

    let weak = window.as_weak();
    let dropped = workspace.clone();
    let listening = Cell::new(false);
    let turn = Cell::new(turn);
    let keeper = silentium::window::Keeper::install_at(window.window(), APP_NAME, place, move |event: &WindowEvent| {
        let Some(window) = weak.upgrade() else { return };
        if !listening.get()
            && let Some(hwnd) = silentium::window::hwnd(window.window())
        {
            listening.set(true);
            let workspace = dropped.clone();
            shutdown::watch(hwnd, move |phase| {
                workspace.ending.set(phase == shutdown::Phase::Ending);
                if phase != shutdown::Phase::Cancelled {
                    let _ = workspace.persist();
                }
            });
            let workspace = dropped.clone();
            carry::listen(hwnd, move |step| workspace.window_moved(step));
            if let Some(notebook) = notebook {
                let workspace = dropped.clone();
                handoff::listen(hwnd, notebook, move |word| {
                    match word {
                        handoff::Word::Files(paths) => {
                            let workspace = workspace.clone();
                            Timer::single_shot(Duration::ZERO, move || workspace.take_files(paths));
                        }
                        handoff::Word::Tab(tab) => return workspace.take_tab(&tab),
                        handoff::Word::Show(path) => {
                            if workspace.state.try_borrow().ok().and_then(|state| state.find(Some(&path))).is_none() {
                                return false;
                            }
                            let workspace = workspace.clone();
                            Timer::single_shot(Duration::ZERO, move || workspace.show_file(&path));
                        }
                        handoff::Word::Over(over) => {
                            let Some(window) = workspace.ui.upgrade() else { return false };
                            if let Some((x, width)) = over {
                                window.set_guest_x((x - window.window().position().x) as f32 / window.window().scale_factor());
                                window.set_guest_width(width as f32);
                                window.set_guest_sliding(true);
                            }
                            window.set_guest_shown(over.is_some());
                        }
                    }
                    true
                });
            }
            // The window can be found now: the next file may come.
            drop(turn.take());
        }
        match event {
            WindowEvent::Focused(true) => dropped.same_settings(),
            WindowEvent::Focused(false) => window.set_rolling(false),
            // The right Alt of some keyboards comes with Ctrl: it writes letters.
            WindowEvent::ModifiersChanged(modifiers) => window.set_alt_held(modifiers.state().alt_key() && !modifiers.state().control_key()),
            // From the emoji panel and the input methods: the fields of Slint get it themselves.
            WindowEvent::Ime(Ime::Commit(text)) if window.get_typing() => {
                let (workspace, text) = (dropped.clone(), text.clone());
                Timer::single_shot(Duration::ZERO, move || {
                    workspace.key(&text, false, false, false);
                });
            }
            WindowEvent::HoveredFile(_) => window.set_drop_hover(true),
            WindowEvent::HoveredFileCancelled => window.set_drop_hover(false),
            WindowEvent::DroppedFile(path) => {
                window.set_drop_hover(false);
                let (workspace, path) = (dropped.clone(), path.clone());
                Timer::single_shot(Duration::ZERO, move || {
                    workspace.open_path(path);
                });
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                window.global::<Theme>().set_scale_factor(*scale_factor as f32);
                let workspace = dropped.clone();
                Timer::single_shot(Duration::ZERO, move || {
                    workspace.style();
                    workspace.paint();
                });
            }
            _ => {}
        }
    });

    let weak = window.as_weak();
    window.on_minimize_window(move || {
        if let Some(window) = weak.upgrade() {
            window.window().set_minimized(true);
        }
    });
    let owner = workspace.clone();
    window.window().on_close_requested(move || if owner.close_window() { CloseRequestResponse::HideWindow } else { CloseRequestResponse::KeepWindowShown });
    let hide = |owner: &Workspace| {
        if let Some(window) = owner.ui.upgrade() {
            let _ = window.hide();
        }
    };
    let owner = workspace.clone();
    window.on_close_window(move || {
        if owner.close_window() {
            hide(&owner);
        }
    });
    let owner = workspace.clone();
    window.on_confirm_answered(move |save| {
        if owner.answer(save) {
            hide(&owner);
        }
    });
    let owner = workspace.clone();
    window.on_rename_tab(move |index, typed| {
        let renamed = owner.rename(index.max(0) as usize, &typed);
        if let Err(error) = &renamed {
            owner.note(error);
        }
        renamed.is_ok()
    });
    let owner = workspace.clone();
    window.on_format_tab(move |index, format| {
        if let Err(error) = owner.set_format(index.max(0) as usize, format == 1) {
            owner.note(&error);
        }
    });
    let owner = workspace.clone();
    window.on_show_in_folder(move |index| {
        if let Some(path) = owner.state.borrow().tabs.get(index.max(0) as usize).and_then(|doc| doc.path.as_deref()) {
            show_in_folder(path);
        }
    });
    let owner = workspace.clone();
    window.on_drag_window(move |x, y, width, height, grip_x, grip_y| owner.drag_window([x, y, width, height], (grip_x, grip_y)));
    let owner = workspace.clone();
    window.on_roll(move |x, y| owner.roll(x, y));
    let owner = workspace.clone();
    window.on_highlighted(move || {
        if let Some(colors) = owner.highlighter.take() {
            owner.editor.borrow_mut().set_colors(colors);
            owner.paint();
        }
    });
    let owner = workspace.clone();
    window.on_theme_changed(move || owner.restyle());
    let owner = workspace.clone();
    window.on_caret_placed(move || owner.tell_caret());
    let owner = workspace.clone();
    window.on_editor_resized(move |width, height| {
        owner.editor.borrow_mut().set_viewport(width, height);
        owner.paint();
    });
    let owner = workspace.clone();
    window.on_editor_scrolled(move |scroll| {
        if (scroll - owner.shown_scroll.get()).abs() < 0.01 {
            return;
        }
        owner.shown_scroll.set(scroll);
        owner.guard(|editor| editor.set_scroll(scroll));
        owner.paint();
    });
    let owner = workspace.clone();
    window.on_editor_key(move |text, control, shift, alt| owner.key(&text, control, shift, alt));
    let owner = workspace.clone();
    window.on_editor_press(move |x, y, shift, control, alt| owner.press(x, y, shift, control, alt));
    let owner = workspace.clone();
    window.on_editor_link(move |x, y| owner.guard(|editor| editor.link_at(x, y)).flatten().is_some());
    let owner = workspace.clone();
    window.on_editor_drag(move |x, y| {
        owner.guard(|editor| editor.drag(x, y));
        owner.paint();
    });
    let owner = workspace.clone();
    let last = Cell::new(std::time::Instant::now());
    window.on_editor_drag_on(move || {
        // The moments are not even: a picture takes its time.
        let seconds = last.replace(std::time::Instant::now()).elapsed().as_secs_f32().min(0.05);
        if owner.guard(|editor| editor.drag_on(seconds)).unwrap_or_default() {
            owner.paint();
        }
    });
    let owner = workspace.clone();
    window.on_editor_release(move |put| {
        if owner.guard(|editor| editor.release(put)).unwrap_or_default().edited {
            owner.edited();
        }
        owner.paint();
    });
    let owner = workspace.clone();
    window.on_editor_reach(move |x, y, near| {
        if owner.guard(|editor| editor.reach(near.then_some((x, y)))).unwrap_or(true) {
            owner.paint();
        }
    });
    let owner = workspace.clone();
    window.on_editor_sideways(move |x, y, delta| {
        let moved = owner.guard(|editor| editor.scroll_sideways(x, y, delta)).unwrap_or_default();
        if moved {
            owner.paint();
        }
        moved
    });
    let owner = workspace.clone();
    window.on_toc_picked(move |index| owner.show_section(index.max(0) as usize));
    let owner = workspace.clone();
    window.on_create_tab(move || {
        let mut state = owner.state.borrow_mut();
        state.tabs.push(Document::default());
        let index = state.tabs.len() - 1;
        drop(state);
        owner.switch(index);
    });
    let owner = workspace.clone();
    window.on_open_file(move || {
        let Some(window) = owner.ui.upgrade() else { return };
        match silentium::file_dialog::open(window.window()) {
            Ok(Some(path)) => {
                owner.open_path(path);
            }
            Ok(None) => {}
            Err(error) => owner.note(&error.to_string()),
        }
    });
    let owner = workspace.clone();
    window.on_save_file(move |choose| {
        if let Err(error) = owner.save(choose) {
            owner.note(&error.to_string());
        }
    });
    let owner = workspace.clone();
    window.on_activate(move |index| {
        if owner.state.borrow().active != index as usize {
            owner.switch(index as usize);
        }
    });
    let owner = workspace.clone();
    window.on_next_tab(move || {
        let index = {
            let s = owner.state.borrow();
            (s.active + 1) % s.tabs.len()
        };
        owner.switch(index);
    });
    let owner = workspace.clone();
    window.on_close_tab(move || owner.close(false));
    let owner = workspace.clone();
    window.on_reopen_tab(move || owner.reopen());
    let owner = workspace.clone();
    window.on_move_tab(move |from, to| owner.move_tab(from.max(0) as usize, to.max(0) as usize));
    let owner = workspace.clone();
    window.on_tab_lifted(move |x, y, width, height, grip_x, grip_y| owner.lift_tab([x, y, width, height], (grip_x, grip_y)));
    let owner = workspace.clone();
    window.on_tab_carried(move || {
        if let Some(carrier) = &*owner.carried.borrow() {
            carrier.follow();
        }
    });
    let owner = workspace.clone();
    window.on_tab_lowered(move || drop(owner.carried.take()));
    let owner = workspace.clone();
    window.on_tab_dropped(move |index| {
        owner.drop_tab(index.max(0) as usize);
    });
    let owner = workspace.clone();
    window.on_change_mode(move |index| {
        {
            let mut state = owner.state.borrow_mut();
            let doc = state.active_mut();
            doc.mode = match (doc.kind(), index) {
                (Kind::Code, 0) => Mode::Source,
                (Kind::Code, _) => Mode::Live,
                (_, 0) => Mode::Live,
                (_, 1) => Mode::Source,
                _ => Mode::Read,
            };
        }
        let (_, view, language) = owner.state.borrow().active().presentation();
        owner.guard(|editor| editor.set_view(view, language));
        owner.sync();
        owner.recolor(true);
        owner.paint();
        owner.deferred_save();
    });
    let owner = workspace.clone();
    window.on_look_for(move |typed| owner.look_for(&typed));
    let owner = workspace.clone();
    window.on_next_match(move |back| owner.next_match(back));
    let owner = workspace.clone();
    window.on_search_opened(move || owner.search_opened());
    let owner = workspace.clone();
    window.on_search_closed(move || owner.search_closed());
    let owner = workspace.clone();
    window.on_matches_counted(move || owner.matches_counted());
    let owner = workspace.clone();
    window.on_replace_all(move |pattern, replacement| owner.replace_all(&pattern, &replacement));
    let owner = workspace.clone();
    window.on_external_seen(move || owner.schedule_reload());
    let owner = workspace.clone();
    window.on_reload_external(move || owner.reload_external(true));
    let owner = workspace.clone();
    window.on_keep_external(move || owner.keep_external_edits());
    let weak = window.as_weak();
    let path = settings_path.clone();
    window.on_settings_changed(move || {
        if let Some(window) = weak.upgrade() {
            Settings::of(&window).save(path.as_deref());
        }
    });

    workspace.load();
    workspace.watch_current();
    for path in args {
        workspace.open_path(path);
    }
    // The window gets its size when it is shown: the first picture is drawn then.
    let owner = workspace.clone();
    Timer::single_shot(Duration::ZERO, move || {
        let Some(window) = owner.ui.upgrade() else { return };
        owner.style();
        owner.editor.borrow_mut().set_viewport(window.get_editor_width(), window.get_editor_height());
        owner.paint();
    });
    // The tabs are written (or let go) when the window closes: `close_window`.
    let owner = workspace.clone();
    update::watch(&window, include_str!("../silentium.toml"), "Scriptora", move |window, _| {
        // Everything is in the session, saved or not: the new version opens with it.
        if let Err(error) = owner.persist() {
            owner.note(&format!("Не удалось сохранить черновики: {error}"));
            return None;
        }
        owner.save_timer.stop();
        let _ = window.hide();
        Some(Vec::new())
    });
    #[cfg(feature = "dev")]
    if let Some((mut headless, out)) = snapshot {
        window.show()?;
        headless.play(&out)?;
        return Ok(());
    }
    window.run()?;
    Settings::of(&window).save(settings_path.as_deref());
    keeper.save(window.window());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(title: Option<&str>, path: Option<&str>, text: &str, dirty: bool) -> Document {
        Document { title: title.map(Into::into), path: path.map(Into::into), text: text.into(), dirty, ..Document::default() }
    }

    #[test]
    fn a_tab_without_a_file_has_a_format() {
        assert_eq!(note(None, None, "", false).format(), 0);
        let markdown = note(Some("Без имени.md"), None, "# a", true);
        assert_eq!(markdown.format(), 1);
        assert!(markdown.markdown());
        assert_eq!(markdown.suggested(), PathBuf::from("Без имени.md"));
        assert_eq!(note(None, Some("C:/a.rs"), "", false).format(), -1);
        // Emptied, a new tab has nothing to lose; an emptied file has.
        assert!(!note(None, None, "", true).unsaved());
        assert!(note(None, Some("C:/a.txt"), "", true).unsaved());
    }

    /// Another format waits in the tab until it is saved.
    #[test]
    fn a_conversion_waits_for_saving() {
        let mut doc = note(None, Some("C:/Записи/план.txt"), "# a", false);
        assert!(!doc.changed() && !doc.unsaved());
        doc.convert = Some("md".into());
        assert_eq!(doc.name(), "план.md");
        assert_eq!(doc.path, Some(PathBuf::from("C:/Записи/план.txt")));
        assert_eq!(doc.suggested(), Path::new("C:/Записи/план.md"));
        assert!(doc.markdown() && doc.format() == 1 && doc.changed() && doc.unsaved());
        // It lives through a shutdown with the drafts.
        let kept: Document = serde_json::from_slice(&serde_json::to_vec(&doc).unwrap()).unwrap();
        assert_eq!(kept.convert.as_deref(), Some("md"));
    }

    #[test]
    fn links_and_words_of_a_search() {
        assert_eq!(decoded("%D0%90%20б%2"), "А б%2");
        assert_eq!(anchor("Быстрый старт: 2.0!"), "быстрый-старт-20");
        let found = |text: &str, typed: &str| matcher(typed).unwrap().find(text).map(|found| found.start());
        assert_eq!(found("Да. ЁЖИК (1)", "ёжик (1)"), Some("Да. ".len()));
        assert_eq!(found("abc", "a.c"), None);
    }

    #[test]
    fn drafts_of_a_window_that_is_gone_come_along() {
        let mut session = Session { tabs: vec![Document::default()], active: 0 };
        session.adopt(Session { tabs: vec![note(None, None, "черновик", true), note(None, None, "", false)], active: 1 });
        assert_eq!(session.tabs.len(), 1);
        assert_eq!(session.active().text, "черновик");
        session.tabs.push(note(None, Some("C:/a.txt"), "a", false));
        session.adopt(Session { tabs: vec![note(None, Some("C:/a.txt"), "a", false), note(None, Some("C:/a.txt"), "правка", true)], active: 0 });
        assert_eq!(session.tabs.len(), 3);
        assert_eq!(session.tabs[2].text, "правка");
    }
}

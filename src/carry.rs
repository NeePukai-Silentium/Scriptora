//! A tab carried out of the header: its picture goes with the mouse over the whole screen. The window whose header it
//! comes over shows where the tab would stand and stays above the others meanwhile; elsewhere the outline of the new
//! window it would get goes along. The only tab of a window takes the window along: Windows moves it as by its header,
//! and over the header of another window it gives way to the picture of the tab. What happens when it is let go is up to
//! `main.rs`.

use std::cell::Cell;
use std::ffi::c_void;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DWMWA_CLOAKED, DwmGetWindowAttribute, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, BitBlt, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GetDC, GdiFlush, HDC, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GA_ROOT, GW_HWNDNEXT, GW_HWNDPREV, GWL_EXSTYLE, GetAncestor, GetCursorPos, GetPropW, GetSystemMetrics, GetTopWindow,
    GetWindow, GetWindowLongPtrW, GetWindowRect, HWND_NOTOPMOST, HWND_TOPMOST, IsIconic, IsWindow, IsWindowVisible, PostMessageW, RegisterWindowMessageW,
    SM_SWAPBUTTON, SW_HIDE, SW_SHOWNOACTIVATE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, ShowWindow, ULW_ALPHA,
    UpdateLayeredWindow, WM_EXITSIZEMOVE, WM_MOVING, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    WindowFromPoint,
};
use windows::core::{BOOL, w};

use crate::handoff;

/// «A tab is over your header»: WPARAM — its width, logical pixels, LPARAM — where the mouse is, pixels of the screen;
/// WPARAM 0 — no longer.
pub fn over_message() -> u32 {
    // SAFETY: the name is a constant; Windows gives the same number to every program.
    unsafe { RegisterWindowMessageW(w!("Silentium.Scriptora.Over")) }
}

pub fn cursor() -> (i32, i32) {
    let mut point = POINT::default();
    // SAFETY: the point lives throughout the call.
    let _ = unsafe { GetCursorPos(&mut point) };
    (point.x, point.y)
}

/// The button of the mouse that carries is down. A left-handed mouse is asked for its buttons by their places.
pub fn held() -> bool {
    // SAFETY: plain questions.
    unsafe {
        let button = if GetSystemMetrics(SM_SWAPBUTTON) != 0 { VK_RBUTTON } else { VK_LBUTTON };
        GetAsyncKeyState(button.0.into()) < 0
    }
}

/// The window a tab gets when it is let go away from the headers, as it is outlined on the screen. Pixels.
pub struct Outline {
    pub width: i32,
    pub height: i32,
    /// The transparent edge of our windows on Windows 10.
    pub margin: i32,
    pub radius: f32,
    pub stroke: f32,
    /// Red, green, blue.
    pub color: [u8; 3],
}

/// What is in the hand.
pub enum Load<'a> {
    /// A tab; the mouse holds the window it would get at this place, and that window is outlined so.
    Tab((i32, i32), &'a Outline),
    /// The window with its only tab.
    Window,
}

pub struct Carrier {
    own: HWND,
    /// The notebook of our windows (`handoff::key`).
    notebook: usize,
    /// The height of a header, pixels.
    header: i32,
    /// The width of the tab, logical pixels.
    width: usize,
    ghost: HWND,
    outline: Option<HWND>,
    /// Where the tab was taken, from its corner; from the corner of a window with this tab alone.
    grip: (i32, i32),
    hold: (i32, i32),
    /// The window itself is in the hand.
    whole: bool,
    over: Cell<Option<HWND>>,
    /// The window that `over` was under before it was brought to the front.
    above: Cell<Option<HWND>>,
}

impl Carrier {
    /// `area`: the tab in the window, left, top, width, height, all in pixels.
    pub fn lift(own: HWND, notebook: usize, header: i32, width: usize, area: [i32; 4], grip: (i32, i32), load: Load) -> Option<Self> {
        let ghost = ghost(own, area)?;
        let (hold, outline, whole) = match load {
            Load::Tab(hold, outline) => (hold, outlined(own, outline), false),
            Load::Window => ((0, 0), None, true),
        };
        let carrier =
            Self { own, notebook, header, width: width.max(1), ghost, outline, grip, hold, whole, over: Cell::new(None), above: Cell::new(None) };
        carrier.follow();
        if !whole {
            // SAFETY: the window made above.
            let _ = unsafe { ShowWindow(ghost, SW_SHOWNOACTIVATE) };
        }
        Some(carrier)
    }

    /// The mouse moved.
    pub fn follow(&self) {
        let (x, y) = cursor();
        // SAFETY: our own window, moved without taking the keyboard.
        let _ = unsafe { SetWindowPos(self.ghost, Some(HWND_TOPMOST), x - self.grip.0, y - self.grip.1, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE) };
        let over = self.header_under(x, y);
        let before = self.over.replace(over);
        if before != over {
            if let Some(before) = before {
                tell(before, None);
                self.put_back(before);
            }
            if let Some(over) = over {
                self.raise(over);
            }
            if self.whole {
                self.cloak(over.is_some());
                // SAFETY: our own window.
                let _ = unsafe { ShowWindow(self.ghost, if over.is_some() { SW_SHOWNOACTIVATE } else { SW_HIDE }) };
            }
        }
        if let Some(over) = over {
            tell(over, Some((x, self.width)));
        }
        if let Some(outline) = self.outline {
            let (left, top) = self.corner();
            // SAFETY: our own window; it stays under the picture of the tab.
            unsafe {
                let _ = SetWindowPos(outline, Some(self.ghost), left, top, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE);
                let _ = ShowWindow(outline, if over.is_some() { SW_HIDE } else { SW_SHOWNOACTIVATE });
            }
        }
    }

    /// Another window of the notebook with its header under the mouse.
    fn header_under(&self, x: i32, y: i32) -> Option<HWND> {
        // SAFETY: plain questions about windows; one that is gone gives an error.
        unsafe {
            let window = if self.whole { self.behind(x, y)? } else { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) };
            if window.is_invalid() || window == self.own || GetPropW(window, handoff::MARK).0 as usize != self.notebook {
                return None;
            }
            let mut rect = RECT::default();
            GetWindowRect(window, &mut rect).ok()?;
            (y < rect.top + self.header).then_some(window)
        }
    }

    /// The window under the mouse besides our own, which is there itself. What Windows shows above all — its layouts at
    /// the top of the screen — is not in the way.
    fn behind(&self, x: i32, y: i32) -> Option<HWND> {
        // SAFETY: plain questions about windows.
        unsafe {
            let mut next = GetTopWindow(None).ok();
            while let Some(window) = next {
                let mut rect = RECT::default();
                let there = window != self.own
                    && IsWindowVisible(window).as_bool()
                    && !IsIconic(window).as_bool()
                    && GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & (WS_EX_TOPMOST | WS_EX_TRANSPARENT).0 == 0
                    && GetWindowRect(window, &mut rect).is_ok()
                    && (rect.left..rect.right).contains(&x)
                    && (rect.top..rect.bottom).contains(&y)
                    && !cloaked(window);
                if there {
                    return Some(window);
                }
                next = GetWindow(window, GW_HWNDNEXT).ok();
            }
        }
        None
    }

    /// The window with the header under the mouse is seen whole; the keyboard stays here.
    fn raise(&self, window: HWND) {
        // SAFETY: plain questions and a request about the order of windows.
        unsafe {
            let mut above = GetWindow(window, GW_HWNDPREV).ok();
            while let Some(other) = above
                && !IsWindowVisible(other).as_bool()
            {
                above = GetWindow(other, GW_HWNDPREV).ok();
            }
            let above = above.filter(|&other| GetWindowLongPtrW(other, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 == 0);
            self.above.set(above);
            if above.is_some() {
                // HWND_TOP would leave it under the window with the keyboard. Above all and back down it comes out on
                // top of the usual ones.
                for place in [HWND_TOPMOST, HWND_NOTOPMOST] {
                    let _ = SetWindowPos(window, Some(place), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
                }
            }
        }
    }

    fn put_back(&self, window: HWND) {
        if let Some(above) = self.above.take() {
            // SAFETY: as in `raise`.
            unsafe {
                if IsWindow(Some(above)).as_bool() {
                    let _ = SetWindowPos(window, Some(above), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
                }
            }
        }
    }

    /// Our window is not seen, but goes on under the mouse.
    fn cloak(&self, on: bool) {
        let on = BOOL::from(on);
        // SAFETY: our own window, the value lives throughout the call.
        let _ = unsafe { DwmSetWindowAttribute(self.own, DWMWA_CLOAK, (&raw const on).cast(), size_of::<BOOL>() as u32) };
    }

    /// The tab has gone to the window it was over: that one stays in front.
    pub fn given(self) {
        self.above.set(None);
    }

    /// Where the tab would go if it were let go now.
    pub fn target(&self) -> Option<HWND> {
        self.over.get()
    }

    /// The corner of a window that has the tab under the mouse, just as it is held.
    pub fn corner(&self) -> (i32, i32) {
        let (x, y) = cursor();
        (x - self.hold.0, y - self.hold.1)
    }
}

impl Drop for Carrier {
    fn drop(&mut self) {
        if let Some(over) = self.over.get() {
            tell(over, None);
            self.put_back(over);
            if self.whole {
                self.cloak(false);
            }
        }
        // SAFETY: made by this thread in `layered`.
        unsafe {
            let _ = DestroyWindow(self.ghost);
            if let Some(outline) = self.outline {
                let _ = DestroyWindow(outline);
            }
        }
    }
}

fn cloaked(window: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: the value lives throughout the call.
    let asked = unsafe { DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_of::<u32>() as u32) };
    asked.is_ok() && cloaked != 0
}

/// Windows moves our window with the mouse.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Move {
    Goes,
    LetGo,
    /// Esc: the window is back where it was.
    Undone,
}

/// `told` hears of every move of the window by the mouse, in its thread, for as long as the program runs.
pub fn listen(hwnd: HWND, told: impl Fn(Move) + 'static) {
    const SUBCLASS: usize = 0x5C24;
    let told: Told = Box::new(told);
    let told: &'static Told = Box::leak(Box::new(told));
    // SAFETY: the window belongs to this thread, `told` is never freed.
    let _ = unsafe { SetWindowSubclass(hwnd, Some(moves), SUBCLASS, told as *const Told as usize) };
}

type Told = Box<dyn Fn(Move)>;

unsafe extern "system" fn moves(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM, _id: usize, told: usize) -> LRESULT {
    let step = match message {
        WM_MOVING => Some(Move::Goes),
        WM_EXITSIZEMOVE => Some(if held() { Move::Undone } else { Move::LetGo }),
        _ => None,
    };
    if let Some(step) = step {
        // SAFETY: the pointer given to SetWindowSubclass above. A panic must not cross into Windows.
        let told = unsafe { &*(told as *const Told) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| told(step)));
    }
    // SAFETY: the arguments of this very call.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

fn tell(window: HWND, over: Option<(i32, usize)>) {
    let (x, width) = over.unwrap_or_default();
    // SAFETY: posted numbers; nobody waits for the answer.
    let _ = unsafe { PostMessageW(Some(window), over_message(), WPARAM(width), LPARAM(x as isize)) };
}

/// The picture of the tab, taken from the window itself.
fn ghost(own: HWND, [left, top, width, height]: [i32; 4]) -> Option<HWND> {
    layered(own, width, height, 235, |memory, window, pixels| {
        // SAFETY: both are of this very window and alive here.
        let copied = unsafe { BitBlt(memory, 0, 0, width, height, Some(window), left, top, SRCCOPY).is_ok() && GdiFlush().as_bool() };
        if copied {
            round(pixels, width, height);
        }
        copied
    })
}

/// The outline of a window: a line around it and a faint color inside.
fn outlined(own: HWND, look: &Outline) -> Option<HWND> {
    const INSIDE: f32 = 0.12;
    let (width, height) = (look.width, look.height);
    layered(own, width, height, 255, |_, _, pixels| {
        let edge = look.margin as f32;
        let (half_x, half_y) = (width as f32 / 2.0, height as f32 / 2.0);
        for (row, line) in pixels.chunks_mut(width as usize).enumerate() {
            for (column, pixel) in line.iter_mut().enumerate() {
                // How far inside the rounded rectangle.
                let x = (column as f32 + 0.5 - half_x).abs() - (half_x - edge - look.radius);
                let y = (row as f32 + 0.5 - half_y).abs() - (half_y - edge - look.radius);
                let depth = look.radius - x.max(0.0).hypot(y.max(0.0)) - x.max(y).min(0.0);
                let line = (look.stroke - depth + 0.5).clamp(0.0, 1.0);
                let cover = (depth + 0.5).clamp(0.0, 1.0) * (INSIDE + (1.0 - INSIDE) * line);
                let [red, green, blue] = look.color.map(|channel| (channel as f32 * cover) as u8);
                *pixel = [blue, green, red, (255.0 * cover) as u8];
            }
        }
        true
    })
}

/// A window over everything with a picture (blue, green, red, alpha), which `draw` makes, `false` if it can't. The
/// mouse goes through it.
fn layered(own: HWND, width: i32, height: i32, alpha: u8, draw: impl FnOnce(HDC, HDC, &mut [[u8; 4]]) -> bool) -> Option<HWND> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            // From the top down.
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: everything made here is given back here; the bits belong to the bitmap and are used only while it lives.
    unsafe {
        let window = GetDC(Some(own));
        let memory = CreateCompatibleDC(Some(window));
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bitmap = CreateDIBSection(Some(window), &info, DIB_RGB_COLORS, &mut bits, None, 0);
        let mut made = None;
        if let Ok(bitmap) = bitmap {
            let before = SelectObject(memory, bitmap.into());
            if !bits.is_null() && draw(memory, window, std::slice::from_raw_parts_mut(bits as *mut [u8; 4], width as usize * height as usize)) {
                let style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
                made = CreateWindowExW(style, w!("STATIC"), w!(""), WS_POPUP, 0, 0, width, height, None, None, None, None).ok();
                if let Some(made) = made {
                    let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 };
                    let (size, from) = (SIZE { cx: width, cy: height }, POINT::default());
                    let _ = UpdateLayeredWindow(made, Some(window), None, Some(&size), Some(memory), Some(&from), COLORREF(0), Some(&blend), ULW_ALPHA);
                }
            }
            SelectObject(memory, before);
            let _ = DeleteObject(bitmap.into());
        }
        let _ = DeleteDC(memory);
        ReleaseDC(Some(own), window);
        made
    }
}

/// Leaves of the picture (blue, green, red, alpha) the pill it is.
fn round(pixels: &mut [[u8; 4]], width: i32, height: i32) {
    let radius = height.min(width) as f32 / 2.0;
    for (index, pixel) in pixels.iter_mut().enumerate() {
        let (x, y) = ((index as i32 % width) as f32 + 0.5, (index as i32 / width) as f32 + 0.5);
        let dx = x - x.clamp(radius, width as f32 - radius);
        let cover = (radius - dx.hypot(y - height as f32 / 2.0) + 0.5).clamp(0.0, 1.0);
        for channel in &mut pixel[..3] {
            *channel = (*channel as f32 * cover) as u8;
        }
        pixel[3] = (255.0 * cover) as u8;
    }
}

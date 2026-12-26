//! A file opened from Explorer goes as a tab to the window used last, when the settings say so: this program hands its
//! paths to that window and ends. Several files opened at once start several programs at once, so they take turns: the
//! first one opens a window, the others find it. A tab carried to the header of another window goes the same way, and a
//! file that has a tab in some window already is shown there.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WAIT_ABANDONED, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, EnumWindows, GetPropW, GetWindowThreadProcessId, SC_KEYMENU, SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetPropW, WM_COPYDATA,
    WM_SYSCOMMAND,
};
use windows::core::{BOOL, HSTRING, PCWSTR, w};

pub const MARK: PCWSTR = w!("Silentium.Scriptora.Tabs");
const SUBCLASS: usize = 0x5C22;
/// What the message is about: another program may send one of its own.
const FILES: usize = 0x5C52_4950;
const TAB: usize = 0x5C52_4951;
const SHOW: usize = 0x5C52_4952;

/// What another program of ours tells this window.
pub enum Word {
    Files(Vec<PathBuf>),
    /// A tab let go over the header, as it was written there.
    Tab(Vec<u8>),
    /// This file is wanted: the window shows its tab, if it has one.
    Show(PathBuf),
    /// A tab is carried over the header: where, pixels of the screen, and how wide it is, logical ones; `None` — no
    /// longer.
    Over(Option<(i32, usize)>),
}

type Told = Box<dyn Fn(Word) -> bool>;

/// The windows of one notebook know each other by this number: a check with a folder of its own has other windows.
pub fn key(data: &Path) -> usize {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    data.to_string_lossy().to_lowercase().hash(&mut hasher);
    (hasher.finish() as usize) | 1
}

/// While it is held, other programs opening files wait: either the files are handed over or a window is about to come.
pub struct Turn(HANDLE);

impl Turn {
    pub fn take(key: usize) -> Option<Self> {
        const WAIT: u32 = 5000;
        // SAFETY: the handle is closed below or in `drop`.
        unsafe {
            let mutex = CreateMutexW(None, false, &HSTRING::from(format!("Silentium.Scriptora.{key:x}"))).ok()?;
            let answer = WaitForSingleObject(mutex, WAIT);
            if answer == WAIT_OBJECT_0 || answer == WAIT_ABANDONED {
                return Some(Self(mutex));
            }
            let _ = CloseHandle(mutex);
        }
        None
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        // SAFETY: taken by this thread in `take`.
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

/// The windows of this notebook, the one used last first: Windows lists them from the top one down.
fn windows(key: usize) -> Vec<HWND> {
    struct Search {
        key: usize,
        found: Vec<HWND>,
    }
    unsafe extern "system" fn look(hwnd: HWND, search: LPARAM) -> BOOL {
        // SAFETY: the pointer given to EnumWindows below.
        let search = unsafe { &mut *(search.0 as *mut Search) };
        if unsafe { GetPropW(hwnd, MARK) }.0 as usize == search.key {
            search.found.push(hwnd);
        }
        true.into()
    }
    let mut search = Search { key, found: Vec::new() };
    // SAFETY: `search` lives throughout the call.
    let _ = unsafe { EnumWindows(Some(look), LPARAM(&raw mut search as isize)) };
    search.found
}

/// `true`: a window took the files.
pub fn send(paths: &[PathBuf], key: usize) -> bool {
    let Some(&hwnd) = windows(key).first() else { return false };
    serde_json::to_vec(paths).is_ok_and(|text| tell(hwnd, FILES, &text))
}

/// `true`: a window of the notebook has the file in a tab and shows it. `own`: the window that asks.
pub fn show(path: &Path, key: usize, own: Option<HWND>) -> bool {
    let Ok(text) = serde_json::to_vec(path) else { return false };
    windows(key).into_iter().filter(|&hwnd| Some(hwnd) != own).any(|hwnd| tell(hwnd, SHOW, &text))
}

/// `true`: the window took the tab.
pub fn send_tab(hwnd: HWND, tab: &[u8]) -> bool {
    tell(hwnd, TAB, tab)
}

fn tell(hwnd: HWND, about: usize, text: &[u8]) -> bool {
    let data = COPYDATASTRUCT { dwData: about, cbData: text.len() as u32, lpData: text.as_ptr() as *mut _ };
    let mut taken = 0usize;
    // SAFETY: the data lives until the window has answered.
    unsafe {
        let mut process = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut process));
        // The user has just started this program or let go of a tab in it: it may let the other one come to the front.
        let _ = AllowSetForegroundWindow(process);
        SendMessageTimeoutW(hwnd, WM_COPYDATA, WPARAM(0), LPARAM(&raw const data as isize), SMTO_ABORTIFHUNG, 3000, Some(&mut taken));
    }
    taken == about
}

/// The window takes files and tabs from now on; `told` hears about them in its thread for as long as the program runs
/// and answers whether they are taken.
pub fn listen(hwnd: HWND, key: usize, told: impl Fn(Word) -> bool + 'static) {
    let told: Told = Box::new(told);
    let told: &'static Told = Box::leak(Box::new(told));
    // SAFETY: the window belongs to this thread, `told` is never freed; Windows takes the property off with the window.
    unsafe {
        let _ = SetWindowSubclass(hwnd, Some(take), SUBCLASS, told as *const Told as usize);
        let _ = SetPropW(hwnd, MARK, Some(HANDLE(key as *mut _)));
    }
}

unsafe extern "system" fn take(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM, _id: usize, told: usize) -> LRESULT {
    thread_local! {
        static BUSY: Cell<bool> = const { Cell::new(false) };
        static OVER: u32 = crate::carry::over_message();
    }
    // Alt pressed alone calls the menu of the window, which has none: the next key would be lost. Alt is for the blocks.
    if message == WM_SYSCOMMAND && (wparam.0 & 0xFFF0) as u32 == SC_KEYMENU && lparam.0 == 0 {
        return LRESULT(0);
    }
    let mut about = 0;
    let word = if message == WM_COPYDATA && lparam.0 != 0 {
        // SAFETY: Windows gives a copy of the sender's data for the time of this message.
        let data = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
        about = data.dwData;
        let bytes = if data.lpData.is_null() { &[] } else { unsafe { std::slice::from_raw_parts(data.lpData as *const u8, data.cbData as usize) } };
        match about {
            FILES => serde_json::from_slice(bytes).ok().map(Word::Files),
            TAB => Some(Word::Tab(bytes.to_vec())),
            SHOW => serde_json::from_slice(bytes).ok().map(Word::Show),
            _ => None,
        }
    } else if message == OVER.with(|over| *over) {
        Some(Word::Over((wparam.0 != 0).then_some((lparam.0 as i32, wparam.0))))
    } else {
        None
    };
    if let Some(word) = word
        && !BUSY.replace(true)
    {
        // SAFETY: the pointer given to SetWindowSubclass above. A panic must not cross into Windows.
        let told = unsafe { &*(told as *const Told) };
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| told(word))).unwrap_or(false);
        BUSY.set(false);
        return LRESULT(if done { about as isize } else { 0 });
    }
    // SAFETY: the arguments of this very call.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;
    use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_POPUP, WINDOW_EX_STYLE};

    #[test]
    fn files_reach_the_window_of_their_notebook() {
        let mine = key(Path::new("C:/test/notebook"));
        assert_eq!(mine, key(Path::new("c:/TEST/notebook")));
        assert!(!send(&[PathBuf::from("a.txt")], mine));
        // SAFETY: a window that is never shown, made and destroyed here.
        unsafe {
            let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("test"), WS_POPUP, 0, 0, 1, 1, None, None, None, None).unwrap();
            let heard = Rc::new(RefCell::new(Vec::new()));
            let sink = heard.clone();
            listen(hwnd, mine, move |word| match word {
                Word::Files(paths) => {
                    sink.borrow_mut().extend(paths);
                    true
                }
                Word::Tab(tab) => tab == b"taken",
                Word::Show(path) => path.ends_with("открытый.txt"),
                Word::Over(_) => false,
            });
            assert!(send_tab(hwnd, b"taken") && !send_tab(hwnd, b"not taken"));
            assert!(send(&[PathBuf::from("C:/Записи/a.txt"), PathBuf::from("b.md")], mine));
            assert_eq!(heard.borrow().len(), 2);
            let open = Path::new("C:/Записи/открытый.txt");
            assert!(show(open, mine, None) && !show(open, mine, Some(hwnd)) && !show(Path::new("C:/a.txt"), mine, None));
            assert!(!send(&[PathBuf::from("a.txt")], key(Path::new("C:/other"))));
            DestroyWindow(hwnd).unwrap();
        }
        let turn = Turn::take(mine);
        assert!(turn.is_some());
    }
}

//! Windows is being turned off (or restarted, or the user signs out) with the window open: Windows asks every window
//! and then ends the program without a word, so what is typed is written down right then.

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{WM_ENDSESSION, WM_QUERYENDSESSION};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Windows asks whether it may end; it may still stay on.
    Asked,
    Ending,
    /// Something else stopped it: work goes on.
    Cancelled,
}

type Told = Box<dyn Fn(Phase)>;

const SUBCLASS: usize = 0x5C21;

/// `told` hears about it in the window's thread for as long as the program runs.
pub fn watch(hwnd: HWND, told: impl Fn(Phase) + 'static) {
    let told: Told = Box::new(told);
    let told: &'static Told = Box::leak(Box::new(told));
    // SAFETY: the window belongs to this thread, `told` is never freed.
    unsafe {
        let _ = SetWindowSubclass(hwnd, Some(listen), SUBCLASS, told as *const Told as usize);
    }
}

unsafe extern "system" fn listen(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM, _id: usize, told: usize) -> LRESULT {
    let phase = match message {
        WM_QUERYENDSESSION => Some(Phase::Asked),
        WM_ENDSESSION if wparam.0 != 0 => Some(Phase::Ending),
        WM_ENDSESSION => Some(Phase::Cancelled),
        _ => None,
    };
    if let Some(phase) = phase {
        // SAFETY: the pointer given to SetWindowSubclass above.
        let told = unsafe { &*(told as *const Told) };
        // A panic must not cross into Windows.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| told(phase)));
    }
    // SAFETY: the arguments of this very call.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;
    use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, SendMessageW, WINDOW_EX_STYLE, WINDOW_STYLE};
    use windows::core::w;

    #[test]
    fn the_end_of_windows_is_heard() {
        // SAFETY: a window that is never shown, made and destroyed here.
        unsafe {
            let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("test"), WINDOW_STYLE(0), 0, 0, 1, 1, None, None, None, None).unwrap();
            let heard = Rc::new(RefCell::new(Vec::new()));
            let sink = heard.clone();
            watch(hwnd, move |phase| sink.borrow_mut().push(phase));
            // Windows may end: the window doesn't hold it.
            assert_ne!(SendMessageW(hwnd, WM_QUERYENDSESSION, None, None).0, 0);
            SendMessageW(hwnd, WM_ENDSESSION, Some(WPARAM(0)), None);
            SendMessageW(hwnd, WM_ENDSESSION, Some(WPARAM(1)), None);
            assert_eq!(*heard.borrow(), [Phase::Asked, Phase::Cancelled, Phase::Ending]);
            DestroyWindow(hwnd).unwrap();
        }
    }
}

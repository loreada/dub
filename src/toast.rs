//! A small message over the game after a button or a spoken command: it worked, or why not. It
//! never takes the focus or the clicks, stands where the recording strip is, and fades away.

use std::sync::atomic::{AtomicU8, Ordering};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTOPRIMARY;
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, KillTimer, SetTimer, SetWindowPos, ShowWindow, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, WINDOW_STYLE, WM_TIMER, WS_EX_NOACTIVATE, WS_EX_TRANSPARENT,
};

use crate::hud::scale;
use crate::paint::Mark;

/// How solid the message is while it fades; 255 is fully there.
static ALPHA: AtomicU8 = AtomicU8::new(255);
/// The message has been shown long enough: the fading starts.
const TIMER_SHOWN: usize = 1;
/// One step of the fading.
const TIMER_FADE: usize = 2;

/// Make the message window, hidden, on the thread that calls this.
pub(crate) unsafe fn create() -> HWND {
    crate::paint::window(w!("DubToast"), PCWSTR::null(), Some(wnd_proc), WS_EX_TRANSPARENT | WS_EX_NOACTIVATE, WINDOW_STYLE(0)).unwrap()
}

/// Show a message on the screen `panel` is on, or was on last. A newer one replaces it.
pub(crate) unsafe fn show(toast: HWND, panel: HWND, text: &str, mark: Mark) {
    let (work, dpi) = crate::paint::move_to_screen_of(panel, MONITOR_DEFAULTTOPRIMARY, toast);
    let _ = KillTimer(Some(toast), TIMER_FADE);
    ALPHA.store(255, Ordering::Relaxed);
    let _ = crate::paint::capsule(toast, work.right - scale(24, dpi), work.top + scale(24, dpi), dpi, mark, &crate::panel::capital(text));
    // Topmost again: the recording strip in the same place may be newer.
    let _ = SetWindowPos(toast, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
    SetTimer(Some(toast), TIMER_SHOWN, if mark == Mark::Done { 2000 } else { 6000 }, None);
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg != WM_TIMER {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    if wparam.0 == TIMER_SHOWN {
        let _ = KillTimer(Some(hwnd), TIMER_SHOWN);
        SetTimer(Some(hwnd), TIMER_FADE, 15, None);
        return LRESULT(0);
    }
    // About 0.3 s from solid to gone.
    let alpha = ALPHA.load(Ordering::Relaxed).saturating_sub(13);
    ALPHA.store(alpha, Ordering::Relaxed);
    crate::paint::fade(hwnd, alpha);
    if alpha == 0 {
        let _ = KillTimer(Some(hwnd), TIMER_FADE);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, GetWindowLongPtrW, IsWindowVisible, GWL_EXSTYLE, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    };

    // One test: how solid the message is, is one number for the whole program.
    #[test]
    fn the_message_fades_away_and_a_new_one_is_solid() {
        unsafe {
            let toast = create();
            // The game keeps the focus, and clicks go through to it.
            let style = GetWindowLongPtrW(toast, GWL_EXSTYLE) as u32;
            for (what, flag) in [("topmost", WS_EX_TOPMOST), ("no taskbar button", WS_EX_TOOLWINDOW),
                ("clicks go through", WS_EX_TRANSPARENT), ("see-through", WS_EX_LAYERED), ("no focus", WS_EX_NOACTIVATE)] {
                assert!(style & flag.0 != 0, "{what}");
            }
            assert!(!IsWindowVisible(toast).as_bool());

            // Shown long enough: that timer ends and the fading starts, still solid.
            ALPHA.store(255, Ordering::Relaxed);
            SetTimer(Some(toast), TIMER_SHOWN, 60_000, None);
            wnd_proc(toast, WM_TIMER, WPARAM(TIMER_SHOWN), LPARAM(0));
            assert!(KillTimer(Some(toast), TIMER_SHOWN).is_err(), "it would start again and again");
            assert_eq!(ALPHA.load(Ordering::Relaxed), 255);
            // 20 steps of 15 ms, lighter each time.
            for step in 1..=20 {
                let before = ALPHA.load(Ordering::Relaxed);
                assert!(before > 0, "gone after {} steps", step - 1);
                wnd_proc(toast, WM_TIMER, WPARAM(TIMER_FADE), LPARAM(0));
                assert!(ALPHA.load(Ordering::Relaxed) < before);
            }
            assert_eq!(ALPHA.load(Ordering::Relaxed), 0);
            assert!(KillTimer(Some(toast), TIMER_FADE).is_err(), "the fading must end");
            DestroyWindow(toast).unwrap();

            // The next message is solid from the start. That window is gone, so nothing comes up.
            show(toast, toast, "again", Mark::Done);
            assert_eq!(ALPHA.load(Ordering::Relaxed), 255);
        }
    }
}

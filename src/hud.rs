//! The overlay HUD: a click-through, topmost capsule showing a red dot + timer,
//! plus the global hotkeys (Win+Alt+R and F9). This is the soul of Game Bar.
use std::sync::atomic::Ordering;
use std::sync::LazyLock;
use std::time::Instant;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM, LRESULT};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, MOD_WIN, MOD_ALT, MOD_NOREPEAT, VK_F9, VK_R,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GetSystemMetrics, SetTimer, SetWindowTextW, SM_CXSCREEN, WM_CLOSE, WM_HOTKEY, WM_TIMER,
    WS_EX_NOACTIVATE, WS_EX_TRANSPARENT, WS_VISIBLE,
};
use windows::core::{w, HSTRING, PCWSTR};

/// The panel finds the strip, and with it the recording, by this.
pub(crate) const CLASS: PCWSTR = w!("DubHud");

/// When the strip's clock started: at the first use, which is the start of `hud_thread`.
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

const HOTKEY_RECORD: i32 = 0xB0;
pub(crate) const HOTKEY_CLIP: i32 = 0xB1;

/// Scale a pixel measure by the screen's DPI; 96 dpi is 100 %.
pub(crate) fn scale(v: i32, dpi: u32) -> i32 {
    v * dpi as i32 / 96
}

/// Draw the strip 24 units from the main screen's top right corner. The time is the window's
/// title too: the panel reads it there, it is another process. It stands still once the file
/// is finished.
unsafe fn draw(hwnd: HWND) {
    if crate::ACTIVE_DONE.load(Ordering::Acquire) {
        return;
    }
    let dpi = GetDpiForWindow(hwnd).max(96);
    let secs = START.elapsed().as_secs();
    let text = format!("{}:{:02}", secs / 60, secs % 60);
    let _ = SetWindowTextW(hwnd, &HSTRING::from(&text));
    let margin = scale(24, dpi);
    if let Err(e) = crate::paint::capsule(hwnd, GetSystemMetrics(SM_CXSCREEN) - margin, margin, dpi, crate::paint::Mark::Recording, &text) {
        eprintln!("the recording strip could not be drawn: {e}");
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            draw(hwnd);
            LRESULT(0)
        }
        WM_HOTKEY if matches!(wparam.0 as i32, HOTKEY_RECORD | HOTKEY_CLIP) => {
            crate::toggle_record_from_hud();
            LRESULT(0)
        }
        WM_CLOSE => {
            // End the recording properly; closing at once would leave a video that cannot be played.
            crate::toggle_record_from_hud();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// The stop hint shown at startup, naming only the hotkeys that actually registered.
fn hotkey_line(record_ok: bool, clip_ok: bool) -> String {
    match (record_ok, clip_ok) {
        (true, true) => "stop with Win+Alt+R or F9".to_string(),
        (true, false) => "stop with Win+Alt+R".to_string(),
        (false, true) => "stop with F9".to_string(),
        (false, false) => "no hotkey is free; stop with Ctrl+C".to_string(),
    }
}

/// Run the HUD. Blocks forever; call from a spawned thread.
pub fn hud_thread() -> ! {
    LazyLock::force(&START);
    unsafe {
        let hwnd = crate::paint::window(CLASS, w!("Dub"), Some(wnd_proc), WS_EX_TRANSPARENT | WS_EX_NOACTIVATE, WS_VISIBLE)
            .expect("CreateWindowExW");
        draw(hwnd);
        let record_ok = RegisterHotKey(
            Some(hwnd),
            HOTKEY_RECORD,
            MOD_WIN | MOD_ALT | MOD_NOREPEAT,
            VK_R.0 as u32,
        )
        .is_ok();
        let clip_ok = RegisterHotKey(Some(hwnd), HOTKEY_CLIP, MOD_NOREPEAT, VK_F9.0 as u32).is_ok();
        println!("{}", hotkey_line(record_ok, clip_ok));
        SetTimer(Some(hwnd), 1, 250, None);
        // The strip stays until the program ends; Windows gives its keys back then.
        crate::paint::message_loop();
    }
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_line_names_only_what_registered() {
        assert_eq!(hotkey_line(true, true), "stop with Win+Alt+R or F9");
        assert_eq!(hotkey_line(true, false), "stop with Win+Alt+R");
        assert_eq!(hotkey_line(false, true), "stop with F9");
        assert_eq!(hotkey_line(false, false), "no hotkey is free; stop with Ctrl+C");
    }

    #[test]
    fn the_overlay_measures_scale_with_dpi() {
        // 96 dpi is 100 %: nothing changes.
        assert_eq!(scale(190, 96), 190);
        assert_eq!(scale(40, 96), 40);
        // A 125 % screen: the 190x40 overlay should be 237x50.
        assert_eq!(scale(190, 120), 237);
        assert_eq!(scale(40, 120), 50);
        assert_eq!(scale(24, 120), 30);
        // 200 % doubles everything.
        assert_eq!(scale(190, 192), 380);
        assert_eq!(scale(40, 192), 80);
    }

    #[test]
    fn both_keys_and_closing_the_strip_stop_the_recording() {
        use std::sync::{Arc, atomic::AtomicBool};
        use windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2;
        use windows::Win32::UI::WindowsAndMessaging::IsWindow;
        let window = crate::paint::tests::Hidden::new(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // The panel sends the second number from another process.
        for (msg, id, stops) in [(WM_HOTKEY, 0xB0, true), (WM_HOTKEY, 0xB1, true), (WM_CLOSE, 0, true), (WM_HOTKEY, 0xB2, false)] {
            let stop = Arc::new(AtomicBool::new(false));
            *crate::ACTIVE_STOP.lock().unwrap() = Some(Arc::clone(&stop));
            unsafe { wnd_proc(window.hwnd, msg, WPARAM(id), LPARAM(0)) };
            *crate::ACTIVE_STOP.lock().unwrap() = None;
            assert_eq!(stop.load(Ordering::Relaxed), stops, "message {msg:#x}, {id:#x}");
            // The strip stays until the file is finished.
            assert!(unsafe { IsWindow(Some(window.hwnd)) }.as_bool());
        }
    }
}

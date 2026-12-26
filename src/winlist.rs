//! Top-level window enumeration - the target picker for `record` / `screenshot`.
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::Threading::{
    PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, OpenProcess, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, GetWindowTextLengthW, GetWindowTextW,
    IsIconic, IsWindow, IsWindowVisible,
};
use windows::core::{BOOL, PWSTR};

#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub hwnd: HWND,
    pub title: String,
    pub pid: u32,
    /// Whether the window is minimized. A minimized window gives no picture, so it goes after a
    /// visible match when a window is chosen to record.
    pub minimized: bool,
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // Returning FALSE here STOPS EnumWindows, so every branch must return BOOL(1)
    // to keep walking; we just skip windows we don't care about.
    if IsWindowVisible(hwnd).0 == 0 {
        return BOOL(1);
    }
    let title = window_title(hwnd);
    if title.is_empty() {
        return BOOL(1);
    }
    let wins = &mut *(lparam.0 as *mut Vec<WindowInfo>);
    wins.push(WindowInfo {
        hwnd,
        title,
        pid: window_pid(hwnd),
        minimized: IsIconic(hwnd).as_bool(),
    });
    BOOL(1)
}

/// All visible, titled top-level windows.
pub fn list_windows() -> Vec<WindowInfo> {
    let mut wins: Vec<WindowInfo> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&raw mut wins as isize));
    }
    wins
}

/// The current foreground window, or None.
pub fn foreground_window() -> Option<HWND> {
    let hwnd = unsafe { GetForegroundWindow() };
    (!hwnd.is_invalid()).then_some(hwnd)
}

/// Pick the window to record from a list: the one in front if it matches, else the first match
/// that is not minimized, else the first minimized match. Pure - no call to Windows - so a test can
/// drive the choice with a hand-built list.
pub fn pick_window(wins: &[WindowInfo], needle: &str, foreground: Option<HWND>) -> Option<HWND> {
    let needle = needle.to_lowercase();
    let matches = |w: &WindowInfo| w.title.to_lowercase().contains(&needle);
    wins.iter()
        .find(|w| Some(w.hwnd) == foreground && matches(w))
        .or_else(|| wins.iter().find(|w| !w.minimized && matches(w)))
        .or_else(|| wins.iter().find(|w| matches(w)))
        .map(|w| w.hwnd)
}

/// Find a window whose title contains `needle` (case-insensitive).
/// Prefers the window in front, then a match that is not minimized, then a minimized match.
pub fn find_window(needle: &str) -> Option<HWND> {
    find_window_of(needle, None)
}

/// The same, but when `program` (a full path) is given only among that program's windows.
pub fn find_window_of(needle: &str, program: Option<&str>) -> Option<HWND> {
    let mut wins = list_windows();
    if program.is_some() {
        wins.retain(|w| process_path(w.pid).as_deref() == program);
    }
    pick_window(&wins, needle, foreground_window())
}

/// The title of a window, or an empty string if it has none.
fn window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len == 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let got = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if got == 0 {
        return String::new();
    }
    plain(&String::from_utf16_lossy(&buf[..got as usize]))
}

/// A name another program chose, without control characters and marks that turn the direction of the
/// text: printed raw, they could give the terminal commands or fake lines in the log.
pub fn plain(name: &str) -> String {
    let turns = |c| matches!(c, '\u{061c}' | '\u{2028}' | '\u{2029}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    name.replace(|c: char| c.is_control() || turns(c), " ")
}

/// The full path of a process's program, or None if the process cannot be asked.
pub fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let res = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(handle);
        if res.is_ok() && len > 0 {
            Some(String::from_utf16_lossy(&buf[..len as usize]))
        } else {
            None
        }
    }
}

/// The file name of a process, e.g. "game.exe", or None if the process cannot be asked.
pub fn process_file_name(pid: u32) -> Option<String> {
    let full = process_path(pid)?;
    Some(full.rsplit('\\').next().unwrap_or(&full).to_string())
}

/// The process a window belongs to; 0 when the window is gone.
pub fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid
}

/// Does the window cover its whole screen, the taskbar too?
fn fills_screen(hwnd: HWND) -> bool {
    let mut r = RECT::default();
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe {
        if GetWindowRect(hwnd, &mut r).is_err()
            || !GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool()
        {
            return false;
        }
    }
    let m = mi.rcMonitor;
    r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
}

/// Is this window a game?
pub fn is_game(hwnd: HWND) -> bool {
    match process_path(window_pid(hwnd)) {
        Some(path) => game_rule(&path, &crate::gamedvr::known_games(), || fills_screen(hwnd)),
        None => false,
    }
}

/// The decision of `is_game`: a program Windows lists as a game; or one from a Steam folder that
/// covers the screen, because Windows does not know every game.
fn game_rule(path: &str, known: &[String], fills: impl Fn() -> bool) -> bool {
    let path = path.to_lowercase();
    if known.iter().any(|k| k.to_lowercase() == path) {
        return true;
    }
    path.contains("\\steamapps\\common\\") && fills()
}

/// The name to show for a window: its title, or the program's file name when the window has no
/// title, or "(untitled)" when the process cannot be asked.
pub fn display_name(hwnd: HWND) -> String {
    let title = window_title(hwnd);
    if !title.is_empty() {
        return title;
    }
    match process_file_name(window_pid(hwnd)) {
        Some(name) => plain(&name),
        None => "(untitled)".to_string(),
    }
}

/// The decision "is this still the window it was": true while the handle is still a window owned by
/// the same process. Windows can hand a closed window's handle to a new one, so a different process
/// id means the old window is gone.
pub fn is_same_window(is_window: bool, current_pid: u32, start_pid: u32) -> bool {
    is_window && current_pid == start_pid
}

/// Whether `hwnd` is no longer the window whose process id was `start_pid` at the start.
pub fn window_closed(hwnd: HWND, start_pid: u32) -> bool {
    let is_window = unsafe { IsWindow(Some(hwnd)).as_bool() };
    !is_same_window(is_window, window_pid(hwnd), start_pid)
}

/// Whether `hwnd` is a window that is minimised. A minimised window gives no picture, so the
/// clip recorder does not start a new piece for it until it is restored.
pub fn is_minimized(hwnd: HWND) -> bool {
    unsafe { IsIconic(hwnd).as_bool() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_counts_as_a_game() {
        let known = vec![r"C:\Games\Tarkov\Tarkov.exe".to_string()];
        let rule = |path: &str, fills: bool| game_rule(path, &known, || fills);
        // On Windows' list: also in a window, and however the path is written.
        assert!(rule(r"c:\games\tarkov\tarkov.EXE", false));
        // Another program from the same folder is not that game.
        assert!(!rule(r"C:\Games\Tarkov\Launcher.exe", true));
        // A Steam game Windows does not know: only when it covers the screen.
        assert!(rule(r"D:\SteamLibrary\steamapps\common\New\new.exe", true));
        assert!(!rule(r"D:\SteamLibrary\steamapps\common\New\new.exe", false));
        // A browser with a video over the whole screen.
        assert!(!rule(r"C:\Program Files\Chrome\chrome.exe", true));
    }

    #[test]
    fn the_same_window_decision() {
        // A window still owned by the same process is still the same window.
        assert!(is_same_window(true, 42, 42));
        // The handle is no longer a window.
        assert!(!is_same_window(false, 42, 42));
        // The handle was reused by a different process.
        assert!(!is_same_window(true, 43, 42));
        // Process id 0 (the system session) stays the same.
        assert!(is_same_window(true, 0, 0));
        // A window that moved to another process is treated as closed.
        assert!(!is_same_window(true, 7, 0));
    }

    #[test]
    fn a_visible_window_goes_before_a_minimized_one() {
        let launcher = HWND(std::ptr::dangling_mut());
        let game = HWND(2usize as *mut _);
        // A minimized launcher listed first and a visible game, both matching "dub".
        let wins = vec![
            WindowInfo {
                hwnd: launcher,
                title: "Dub launcher".into(),
                pid: 1,
                minimized: true,
            },
            WindowInfo {
                hwnd: game,
                title: "Dub game".into(),
                pid: 2,
                minimized: false,
            },
        ];
        // Nothing in front: the visible game goes, not the minimized launcher listed first.
        assert_eq!(pick_window(&wins, "dub", None).map(|h| h.0), Some(game.0));
        // The window in front goes first, even when it is the minimized one.
        assert_eq!(
            pick_window(&wins, "dub", Some(launcher)).map(|h| h.0),
            Some(launcher.0)
        );
        // Only a minimized match: it is still found.
        let only_min = vec![WindowInfo {
            hwnd: launcher,
            title: "Dub".into(),
            pid: 1,
            minimized: true,
        }];
        assert_eq!(pick_window(&only_min, "dub", None).map(|h| h.0), Some(launcher.0));
    }
}

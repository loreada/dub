//! The panel's window: `dub panel` starts a hidden `--run` process, waits for its
//! window, and Ctrl+Alt+D toggles the panel over the game. The layout, state and
//! drawing live in `panel.rs`; this file is the window, the hotkey, the engine and
//! the listening thread.

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::process::{ChildStderr, Stdio};
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, HOT_KEY_MODIFIERS, RegisterHotKey, ReleaseCapture, SetCapture, TrackMouseEvent,
    TRACKMOUSEEVENT, TME_LEAVE, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, UnregisterHotKey,
    VIRTUAL_KEY, VK_D, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, FindWindowW,
    GetForegroundWindow, GetWindow, GetWindowLongPtrW, GetWindowTextW, IsIconic, IsWindowVisible, KillTimer,
    PostMessageW, PostQuitMessage, SetForegroundWindow, SetTimer, ShowWindowAsync,
    SW_RESTORE, SW_SHOWNOACTIVATE,
    SetWindowLongPtrW, SetWindowTextW, SetWindowPos, ShowWindow,
    GWLP_USERDATA, GWL_EXSTYLE, GW_HWNDPREV, HWND_NOTOPMOST, HWND_TOPMOST, SW_HIDE,
    SWP_ASYNCWINDOWPOS, SWP_NOMOVE,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_SHOWWINDOW, WINDOW_EX_STYLE, WINDOW_STYLE, WS_EX_LAYERED, WS_EX_TOPMOST, WM_APP, WM_CAPTURECHANGED, WM_CLOSE,
    WM_DESTROY, WM_HOTKEY, WM_LBUTTONUP, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_TIMER,
};

use crate::clip_daemon::{background_command, detach_std_handles};
use crate::paint::Mark;
use crate::panel::Drop;

const CLASS: PCWSTR = w!("DubPanel");
/// The panel's own hotkey id; the HUD uses 0xB0 and 0xB1.
const HOTKEY_PANEL: i32 = 0xB2;
/// An engine ended, well or badly; sent to the panel window itself.
const WM_APP_ENGINE_RESULT: u32 = WM_APP + 1;
/// The listening thread heard a sentence, or it failed; sent to the panel window.
const WM_APP_VOICE_RESULT: u32 = WM_APP + 2;
/// The mouse left the window (WM_MOUSELEAVE lives in Win32_UI_Controls; 675 is the number).
const WM_MOUSELEAVE: u32 = 0x2A3;

/// The timer that looks for a game to record in the background; timer 1 is the open panel's.
const TIMER_GAME: usize = 2;
const GAME_LOOK_MS: u32 = 2000;
/// While the panel is open: the recording's time on the Record button.
const TIMER_CLOCK: usize = 3;

/// The keys that work the panel while it is open. They come as hotkeys, so they work even
/// when Windows did not give the panel the focus. The hotkey's id is its place here + KEY_ID.
const KEYS: [(HOT_KEY_MODIFIERS, VIRTUAL_KEY); 6] = [
    (HOT_KEY_MODIFIERS(0), VK_ESCAPE),
    (HOT_KEY_MODIFIERS(0), VK_RETURN),
    (HOT_KEY_MODIFIERS(0), VK_LEFT),
    (HOT_KEY_MODIFIERS(0), VK_RIGHT),
    (HOT_KEY_MODIFIERS(0), VK_TAB),
    (MOD_SHIFT, VK_TAB),
];
const KEY_ID: i32 = 0xC0;

/// The results of the engines the panel started, in the order they ended. The thread in
/// `start_engine` pushes every end here - a success as well as a failure - so two that end
/// together do not overwrite each other; `WM_APP_ENGINE_RESULT` empties the list.
static ENGINE_RESULTS: Mutex<Vec<(crate::panel::Act, Option<String>)>> = Mutex::new(Vec::new());
/// What the listening thread sends back, in the order it heard: a sentence with the
/// command it means, or the error that ended listening.
/// The thread pushes every event here; `WM_APP_VOICE_RESULT` empties the list.
static VOICE_RESULTS: Mutex<Vec<VoiceEvent>> = Mutex::new(Vec::new());
/// The flag of the thread it comes from: an event whose flag is already set comes from a
/// thread that was switched off, and is dropped.
type VoiceEvent = (Arc<AtomicBool>, Result<Option<crate::voice::Said>, String>);

/// Everything the window proc needs, kept in GWLP_USERDATA.
#[derive(Default)]
struct Ui {
    state: crate::panel::State,
    /// The window the panel opened over; it gets the focus back when the panel closes.
    target: HWND,
    /// The message window over the game, made once in `run_panel`.
    toast: HWND,
    /// The panel has been in front since it opened: from then on, any other window in front
    /// closes it, the game's too.
    had_focus: bool,
    /// How often the game was brought back since the panel opened.
    brought_back: u32,
    /// How many more times the game may be lifted above the windows that cover it.
    lifts: u32,
    open: bool,
    /// Where the open panel's picture is on the screen: its shadow's corner.
    place: (i32, i32),
    /// The row being dragged, while the mouse button is held on a slider.
    drag: Option<usize>,
    /// The flag that ends the listening thread, while it runs. A new Arc each time
    /// listening is switched on, so off and on again quickly cannot wake an old thread.
    voice_stop: Option<Arc<AtomicBool>>,
    /// The window background recording was turned on for by hand; `follow_game` starts it there.
    by_hand: Option<HWND>,
    /// The window the clip recorder was started on for background recording, and its process.
    kept: Option<(HWND, u32)>,
    /// A start or stop of that recorder is still running; its end comes as WM_APP_ENGINE_RESULT.
    changing: bool,
    /// The window in front at the last look: a game is recorded only when it is there twice.
    seen: HWND,
    /// The window the recorder could not start on, so it is not tried again every 2 s.
    refused: HWND,
    /// When a spoken Record last pressed, so "record" said twice does not start two.
    last_spoken_record: Option<Instant>,
    /// The error that arrived while the panel was closed; `open` shows it once more. A newer
    /// one replaces the older: only the newest is ever wanted.
    parked: Option<String>,
}

/// The panel window, found by class and title together: the title only exists once
/// the hotkey is registered, so a window without the title is not "ready" yet.
fn find_panel_window() -> Option<HWND> {
    unsafe { FindWindowW(CLASS, w!("Dub")) }.ok()
}

pub(crate) fn find_hud_window() -> Option<HWND> {
    unsafe { FindWindowW(crate::hud::CLASS, None) }.ok()
}

/// `dub panel`, `dub panel --stop` and the panel itself (`--run`).
pub fn cmd_panel(stop: bool, run: bool) -> anyhow::Result<()> {
    if stop {
        let hwnd = find_panel_window().ok_or_else(|| anyhow::anyhow!("Dub is not running"))?;
        unsafe {
            PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0))?;
        }
        return Ok(());
    }
    if run {
        return run_panel();
    }

    // The parent: wait for a window the child makes, or for the child to die trying.
    if find_panel_window().is_some() {
        println!("Dub is already running");
        return Ok(());
    }
    let mut cmd = background_command(Stdio::piped())?;
    // The child needs the subcommand too: clap will not accept --run alone.
    cmd.arg("panel").arg("--run");
    // Let go of the output: the child must not inherit this process's std handles, or a
    // program reading `dub panel`'s output waits for the background window to end too.
    detach_std_handles();
    let mut child = cmd.spawn()?;
    let stderr = child.stderr.take();
    let last = std::thread::spawn(move || last_line(stderr, "the panel gave no message"));
    let start = Instant::now();
    loop {
        if find_panel_window().is_some() {
            println!("Dub is ready: press Ctrl+Alt+D");
            return Ok(());
        }
        match child.try_wait() {
            Ok(Some(_)) => {
                // It died before the window came up: its last line of stderr says why.
                anyhow::bail!("the panel did not start: {}", last.join().unwrap_or_default());
            }
            Ok(None) => {}
            Err(_) => anyhow::bail!("could not watch the panel process"),
        }
        if start.elapsed() >= Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("the panel did not start within 5 s");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// What a program that Dub started said last on its stderr, or `otherwise`. Blocks until it ends.
fn last_line(stderr: Option<ChildStderr>, otherwise: &str) -> String {
    let mut text = String::new();
    if let Some(mut stderr) = stderr {
        let _ = stderr.read_to_string(&mut text);
    }
    text.lines().last().unwrap_or(otherwise).to_string()
}

/// This file next to dub.exe says that background recording does not start by itself.
fn auto_off_file() -> std::path::PathBuf {
    std::env::current_exe().unwrap_or_default().with_file_name("background-recording.off")
}

fn run_panel() -> anyhow::Result<()> {
    unsafe {
        // Created with no title: the parent looks for class and title together, and the
        // hotkey must be registered before the title can be given, or the parent would
        // report "ready" too early.
        // Without the two flags the strip and the message have: it takes the clicks and the focus.
        let hwnd = crate::paint::window(CLASS, PCWSTR::null(), Some(wnd_proc), WINDOW_EX_STYLE(0), WINDOW_STYLE(0))?;

        if RegisterHotKey(
            Some(hwnd),
            HOTKEY_PANEL,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            VK_D.0 as u32,
        )
        .is_err()
        {
            // On stderr, so the parent's wait reads it: stdout is null in the child.
            anyhow::bail!("Ctrl+Alt+D is used by another program");
        }
        let _ = SetWindowTextW(hwnd, w!("Dub"));

        // Where drawing fails nothing could ever be seen: say so now.
        crate::panel::picture(96, &crate::panel::State::new())?;
        let ui = Ui {
            state: crate::panel::State { auto: !auto_off_file().exists(), ..crate::panel::State::new() },
            toast: crate::toast::create(),
            ..Default::default()
        };
        // Sound is on whenever Dub starts, also after a crash with it off.
        let _ = crate::clip::set_sound(&crate::clip::control_dir(), true);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(Box::new(ui)) as isize);
        SetTimer(Some(hwnd), TIMER_GAME, GAME_LOOK_MS, None);
        crate::paint::message_loop();
    }
    Ok(())
}

/// The window's procedure. The Ui lives in GWLP_USERDATA; before it is set there
/// (the first few messages) the default procedure handles everything.
unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let ui_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if ui_ptr == 0 {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let ui = &mut *(ui_ptr as *mut Ui);
    match msg {
        WM_HOTKEY => {
            let id = wparam.0 as i32;
            if id == HOTKEY_PANEL {
                if ui.open {
                    close(ui, hwnd);
                } else {
                    open(ui, hwnd);
                }
            } else if let Some((_, vk)) = KEYS.get((id - KEY_ID) as usize) {
                // A key pressed just before the panel closed may still arrive here.
                if ui.open {
                    key(ui, hwnd, *vk);
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_GAME {
                follow_game(ui, hwnd);
            } else if wparam.0 == TIMER_CLOCK {
                if look_at_recording(ui) {
                    redraw(ui, hwnd);
                }
            } else if ui.open {
                look_after(ui, hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = mouse_pos(hwnd, lparam);
            if let Some(row) = ui.drag {
                // Dragging: the volume comes from the x alone, and the mouse may leave
                // the row or the window. Set and repaint only when the number changed;
                // no hover meanwhile.
                let vol = crate::panel::volume_at(x);
                if ui.state.rows.get(row).is_some_and(|r| r.volume != vol) {
                    set_volume(ui, hwnd, row, vol);
                }
                return LRESULT(0);
            }
            let act = crate::panel::hit(x, y, &ui.state);
            if act != ui.state.hover {
                ui.state.hover = act;
                redraw(ui, hwnd);
            }
            // Ask for WM_MOUSELEAVE when the mouse leaves the window.
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut tme);
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if ui.state.hover.is_some() {
                ui.state.hover = None;
                redraw(ui, hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = mouse_pos(hwnd, lparam);
            if !crate::panel::inside(x, y, &ui.state) {
                // On the shadow: a click on the game, which closes the panel.
                close(ui, hwnd);
            } else if let Some((row, vol)) = crate::panel::slider_at(x, y, &ui.state) {
                // A press on a slider starts the drag: the window keeps the mouse even
                // when it leaves, and the volume is set at once.
                ui.drag = Some(row);
                let _ = SetCapture(hwnd);
                set_volume(ui, hwnd, row, vol);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if ui.drag.is_some() {
                // The drag ends; the volume was set on every move. No button is pressed
                // at this place.
                ui.drag = None;
                let _ = ReleaseCapture();
                return LRESULT(0);
            }
            let (x, y) = mouse_pos(hwnd, lparam);
            if let Some(act) = crate::panel::hit(x, y, &ui.state) {
                press(ui, hwnd, act);
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            // Windows took the mouse away (another window came to the front): the drag
            // ends as if the button were released.
            ui.drag = None;
            LRESULT(0)
        }
        WM_APP_VOICE_RESULT => {
            // Every sentence the listening thread heard comes here. An event whose flag
            // is already set comes from a thread that was switched off - its microphone
            // is going away or gone - and is dropped; whatever turns voice off sets the
            // flag. An error switches voice off and is shown like an engine's error.
            let events = std::mem::take(&mut *VOICE_RESULTS.lock().unwrap());
            for (flag, event) in events {
                if flag.load(Ordering::Relaxed) {
                    continue;
                }
                match event {
                    Ok(said) => spoken_word(ui, hwnd, said),
                    Err(line) => {
                        // The flag is set before letting go of it: the microphone of a
                        // thread that failed must never stay open while the button is
                        // dark. A newer thread has its own flag.
                        flag.store(true, Ordering::Relaxed);
                        ui.state.voice = false;
                        ui.voice_stop = None;
                        if ui.open {
                            redraw(ui, hwnd);
                        } else {
                            ui.parked = Some(line.clone());
                        }
                        tell(ui, hwnd, crate::panel::engine_reason(&line));
                    }
                }
            }
            LRESULT(0)
        }
        WM_APP_ENGINE_RESULT => {
            // Every engine end comes here, in the order it ended, and becomes a message. An
            // error that arrived while the panel was closed stays for the next open too.
            let results = std::mem::take(&mut *ENGINE_RESULTS.lock().unwrap());
            for (act, err) in results {
                if act == crate::panel::Act::Keep {
                    ui.changing = false;
                    ui.state.keep = crate::clip::running();
                    if err.is_some() && !ui.state.keep {
                        if let Some((game, _)) = ui.kept.take() {
                            ui.refused = game;
                        }
                    }
                    redraw(ui, hwnd);
                    if err.is_none() && ui.kept.is_some() && !ui.open {
                        crate::toast::show(ui.toast, hwnd, "Background recording started", Mark::Done);
                    }
                }
                if err.is_some() && !ui.open {
                    ui.parked = err.clone();
                }
                if let Some(text) = crate::panel::message(act, err.as_deref()) {
                    crate::toast::show(ui.toast, hwnd, &text, if err.is_some() { Mark::Failed } else { Mark::Done });
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // Nobody would stop the recorder when the game closes.
            if ui.kept.take().is_some() {
                start_engine(hwnd.0 as isize, crate::panel::Act::Keep, crate::panel::keep_command(None));
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = crate::clip::set_sound(&crate::clip::control_dir(), true);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Where the mouse is, in the panel's units.
unsafe fn mouse_pos(hwnd: HWND, lparam: LPARAM) -> (i32, i32) {
    let dpi = GetDpiForWindow(hwnd).max(96) as i32;
    let unit = |pixels: isize| (pixels as i16 as i32 * 96).div_euclid(dpi) - crate::paint::MARGIN;
    (unit(lparam.0), unit(lparam.0 >> 16))
}

/// Say what went wrong, where the recording strip is.
unsafe fn tell(ui: &Ui, hwnd: HWND, text: &str) {
    crate::toast::show(ui.toast, hwnd, text, Mark::Failed);
}

/// Open the panel over the window that is in front.
unsafe fn open(ui: &mut Ui, hwnd: HWND) {
    let target = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
    ui.target = target;
    look_at_recording(ui);
    ui.state.keep = crate::clip::running();
    ui.state.hover = None;
    ui.state.focus = None;
    // A failure that arrived while the panel was closed is shown once more.
    let parked = ui.parked.take();
    ui.state.drop = None;
    ui.open = true;

    let (work, dpi) = crate::paint::move_to_screen_of(target, MONITOR_DEFAULTTONEAREST, hwnd);
    let w = crate::hud::scale(crate::panel::PANEL_W, dpi);
    let margin = crate::hud::scale(crate::paint::MARGIN, dpi);
    ui.place = (
        work.left + (work.right - work.left - w).max(0) / 2 - margin,
        work.top + crate::hud::scale(80, dpi) - margin,
    );
    redraw(ui, hwnd);
    let _ = SetWindowPos(
        hwnd,
        Some(HWND_TOPMOST),
        0,
        0,
        0,
        0,
        SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
    );
    if let Some(line) = parked {
        crate::toast::show(ui.toast, hwnd, crate::panel::engine_reason(&line), Mark::Failed);
    }
    for (i, (modifiers, vk)) in KEYS.iter().enumerate() {
        // Best effort: a key another program holds is only missing here, the mouse still works.
        let _ = RegisterHotKey(Some(hwnd), KEY_ID + i as i32, *modifiers | MOD_NOREPEAT, vk.0 as u32);
    }
    // The focus makes the game let go of the mouse. Windows allows this because the key press
    // came to us.
    ui.had_focus = false;
    ui.brought_back = 0;
    ui.lifts = 0;
    let _ = SetForegroundWindow(hwnd);
    SetTimer(Some(hwnd), 1, 15, None);
    SetTimer(Some(hwnd), TIMER_CLOCK, 250, None);
}

/// While the panel is open: close it when another window comes to the front, and bring the
/// game back when it minimised itself because it lost the focus (Deadlock does, even in
/// borderless), so that it stays visible behind the panel.
unsafe fn look_after(ui: &mut Ui, hwnd: HWND) {
    let front = GetForegroundWindow();
    if front == hwnd {
        ui.had_focus = true;
        // Three times at most: a game that insists on it must not flicker for ever.
        if IsIconic(ui.target).as_bool() {
            if ui.brought_back < 3 {
                ui.brought_back += 1;
                ui.lifts = 20;
                let _ = ShowWindowAsync(ui.target, SW_SHOWNOACTIVATE);
            }
        } else if ui.lifts > 0 && covered(ui.target) {
            // It comes back below the windows that were behind it, and one try was not enough
            // for Deadlock. Topmost and back again leaves it above all but the topmost ones,
            // so the panel stays above it.
            ui.lifts -= 1;
            for place in [HWND_TOPMOST, HWND_NOTOPMOST] {
                let _ = SetWindowPos(
                    ui.target,
                    Some(place),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                );
            }
        }
    } else if !front.is_invalid() && (ui.had_focus || front != ui.target) {
        // For a moment while windows change there is none in front; that is not a change.
        hide(ui, hwnd);
    }
}

/// Background recording: start the clip recorder when a game is in front, and stop it when that
/// game has closed or another game took its place. While it is not automatic, start it where it was
/// turned on by hand, and stop it when it is turned off. Called every 2 s and by its switches. A recorder somebody started
/// with `dub clip start` is left alone.
unsafe fn follow_game(ui: &mut Ui, hwnd: HWND) {
    let front = GetForegroundWindow();
    let twice = front == ui.seen;
    ui.seen = front;
    let running = crate::clip::running();
    if running != ui.state.keep && !ui.changing {
        ui.state.keep = running;
        redraw(ui, hwnd);
    }
    if ui.changing {
        return;
    }
    let start_on = if running {
        let Some((game, pid)) = ui.kept else { return };
        let other = ui.state.auto
            && twice
            && front != game
            && (crate::winlist::window_pid(front) != pid || !IsWindowVisible(game).as_bool())
            && crate::winlist::is_game(front);
        let wanted = ui.state.auto || ui.state.manual;
        if wanted && !other && !crate::winlist::window_closed(game, pid) {
            ui.by_hand = None;
            return;
        }
        ui.kept = None;
        // Turned on by hand again before it stopped: it starts on the new window next.
        ui.state.manual = ui.by_hand.is_some();
        None
    } else if let Some(window) = ui.by_hand.take() {
        ui.kept = Some((window, crate::winlist::window_pid(window)));
        Some(window.0 as isize)
    } else {
        ui.kept = None;
        if ui.state.manual {
            // It ended by itself.
            ui.state.manual = false;
            redraw(ui, hwnd);
        }
        if !ui.state.auto
            || !twice
            || front == ui.refused
            || IsIconic(front).as_bool()
            || !crate::winlist::is_game(front)
        {
            return;
        }
        ui.kept = Some((front, crate::winlist::window_pid(front)));
        Some(front.0 as isize)
    };
    ui.changing = true;
    start_engine(hwnd.0 as isize, crate::panel::Act::Keep, crate::panel::keep_command(start_on));
}

/// Is an ordinary window above this one? Topmost and see-through ones (overlays) do not count.
unsafe fn covered(target: HWND) -> bool {
    let mut above = GetWindow(target, GW_HWNDPREV);
    while let Ok(window) = above {
        let style = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32;
        if IsWindowVisible(window).as_bool()
            && !IsIconic(window).as_bool()
            && style & (WS_EX_TOPMOST.0 | WS_EX_LAYERED.0) == 0
        {
            return true;
        }
        above = GetWindow(window, GW_HWNDPREV);
    }
    false
}

/// One of the `KEYS` was pressed while the panel is open.
unsafe fn key(ui: &mut Ui, hwnd: HWND, vk: VIRTUAL_KEY) {
    match vk {
        VK_ESCAPE if ui.state.drop.is_some() => {
            ui.state.drop = None;
            ui.state.focus = None;
            redraw(ui, hwnd);
        }
        VK_ESCAPE => close(ui, hwnd),
        VK_RETURN => {
            let act = ui.state.focus.unwrap_or(crate::panel::Act::Record);
            press(ui, hwnd, act);
        }
        _ => {
            let back = vk == VK_LEFT || (vk == VK_TAB && GetAsyncKeyState(VK_SHIFT.0 as i32) < 0);
            ui.state.focus = Some(crate::panel::next(ui.state.focus, back, &ui.state));
            redraw(ui, hwnd);
        }
    }
}

/// Draw the panel as it is now, in the size its state needs; its place stays.
unsafe fn redraw(ui: &mut Ui, hwnd: HWND) {
    crate::panel::settle(&mut ui.state);
    if ui.open {
        let shown = crate::panel::picture(GetDpiForWindow(hwnd).max(96), &ui.state)
            .and_then(|picture| picture.show(hwnd, ui.place.0, ui.place.1));
        if let Err(e) = shown {
            crate::toast::show(ui.toast, hwnd, &format!("the panel could not be drawn: {e}"), Mark::Failed);
        }
    }
}

/// Is a recording running, and how long already? The recording strip has it as its title.
unsafe fn recording_clock() -> Option<String> {
    let mut text = [0u16; 16];
    let n = GetWindowTextW(find_hud_window()?, &mut text).max(0) as usize;
    Some(String::from_utf16_lossy(&text[..n]))
}

/// The recording and its time, for the open panel.
unsafe fn look_at_recording(ui: &mut Ui) -> bool {
    let clock = recording_clock();
    let recording = clock.is_some();
    let clock = clock.unwrap_or_default();
    let changed = recording != ui.state.recording || clock != ui.state.clock;
    ui.state.recording = recording;
    ui.state.clock = clock;
    changed
}

/// Close the panel: give the focus back to the target, then hide.
unsafe fn close(ui: &mut Ui, hwnd: HWND) {
    if IsIconic(ui.target).as_bool() {
        // It minimised itself for us and was not back yet.
        let _ = ShowWindowAsync(ui.target, SW_RESTORE);
    }
    let _ = SetForegroundWindow(ui.target);
    hide(ui, hwnd);
}

/// Hide the panel and give its keys back at once: until then the game does not get them.
unsafe fn hide(ui: &mut Ui, hwnd: HWND) {
    for i in 0..KEYS.len() as i32 {
        let _ = UnregisterHotKey(Some(hwnd), KEY_ID + i);
    }
    let _ = KillTimer(Some(hwnd), 1);
    let _ = KillTimer(Some(hwnd), TIMER_CLOCK);
    ui.open = false;
    ui.drag = None;
    let _ = ShowWindow(hwnd, SW_HIDE);
}

/// Set one row's volume from a drag: the state and the sessions follow. A muted row
/// moved above 0 also loses its mute, or the drag changes nothing you can hear.
unsafe fn set_volume(ui: &mut Ui, hwnd: HWND, row: usize, volume: i32) {
    let Some(r) = ui.state.rows.get(row) else { return };
    let unmute = r.muted && volume > 0;
    let muted = if unmute { Some(false) } else { None };
    if let Err(e) = crate::audio::set_row(r, Some(volume), muted) {
        tell(ui, hwnd, &format!("the volume did not change: {e}"));
        return;
    }
    if let Some(r) = ui.state.rows.get_mut(row) {
        r.volume = volume;
        if unmute {
            r.muted = false;
        }
    }
    redraw(ui, hwnd);
}

/// A button was pressed: change the state, then either start the engine or send
/// the stop to the HUD. Record, Save and Shot close the panel; the rest leave it open.
unsafe fn press(ui: &mut Ui, hwnd: HWND, act: crate::panel::Act) {
    let engine_act = crate::panel::press(&mut ui.state, act);
    // Opening Volume reads the rows; a mute button is applied to the sessions at once.
    match act {
        crate::panel::Act::Open(Drop::Volume) if ui.state.drop.is_some() => match crate::audio::mixer() {
            Ok(rows) => ui.state.rows = rows,
            Err(e) => {
                ui.state.drop = None;
                tell(ui, hwnd, &format!("the audio devices could not be read: {e}"));
            }
        },
        crate::panel::Act::Mute(i) => {
            if let Some(row) = ui.state.rows.get(i) {
                let muted = row.muted;
                if let Err(e) = crate::audio::set_row(row, None, Some(muted)) {
                    tell(ui, hwnd, &format!("the mute did not change: {e}"));
                }
            }
        }
        crate::panel::Act::Sound => {
            if let Err(e) = crate::clip::set_sound(&crate::clip::control_dir(), ui.state.sound) {
                tell(ui, hwnd, &format!("the background recording's sound did not change: {e}"));
            }
        }
        crate::panel::Act::Auto => {
            let file = auto_off_file();
            let saved = if ui.state.auto { std::fs::remove_file(file) } else { std::fs::write(file, "") };
            if let Err(e) = saved {
                tell(ui, hwnd, &format!("the setting is not remembered: {e}"));
            }
            ui.by_hand = None;
            follow_game(ui, hwnd);
        }
        crate::panel::Act::Manual => {
            ui.by_hand = if ui.state.manual { Some(ui.target) } else { None };
            follow_game(ui, hwnd);
        }
        crate::panel::Act::Voice => {
            // `press` has already turned the state; now the thread follows it.
            if ui.state.voice {
                // Just turned on: a new flag and a new thread.
                start_listening(ui, hwnd);
            } else if let Some(flag) = ui.voice_stop.take() {
                // Just turned off: set the flag. The thread ends within 100 ms or after
                // the sentence it is hearing; no waiting on the window's thread.
                flag.store(true, Ordering::Relaxed);
            }
        }
        _ => {}
    }
    // A button that is gone now cannot keep the keyboard's place.
    if ui.state.focus.is_some_and(|act| !crate::panel::items(&ui.state).iter().any(|b| b.act == act)) {
        ui.state.focus = None;
    }
    // The picture must show the new state: the rest leave the panel open.
    redraw(ui, hwnd);
    let Some(engine_act) = engine_act else {
        return; // The rest change the state only.
    };
    if act == crate::panel::Act::Record && ui.state.recording {
        start_or_stop(ui, hwnd, ui.target, engine_act);
        close(ui, hwnd);
        return;
    }
    close(ui, hwnd);
    start_or_stop(ui, hwnd, ui.target, engine_act);
}

/// Start or stop the engine a pressed button means, over `target`. A Record while
/// recording stops through the HUD's clip hotkey - measured, the
/// recording was saved 0.07 s later. The rest are engine arguments. The panel's press
/// and a spoken word with the panel closed share it.
unsafe fn start_or_stop(ui: &Ui, hwnd: HWND, target: HWND, engine_act: crate::panel::Act) {
    if engine_act == crate::panel::Act::Record && ui.state.recording {
        if let Some(hud) = find_hud_window() {
            let _ = PostMessageW(
                Some(hud),
                WM_HOTKEY,
                WPARAM(crate::hud::HOTKEY_CLIP as usize),
                LPARAM(0),
            );
        }
        return;
    }
    if let Some(args) = crate::panel::command(engine_act, &ui.state, target.0 as isize) {
        start_engine(hwnd.0 as isize, engine_act, args);
    }
}

/// A spoken word becomes a press, as if the button were clicked. `recording` and
/// `keep` are read fresh, as in `open`, never from the last opening. With the panel
/// open it is pressed as usual; closed, the engine starts or stops over the window in
/// front, with no focus change.
unsafe fn spoken_word(ui: &mut Ui, hwnd: HWND, said: Option<crate::voice::Said>) {
    let Some(said) = said else { return };
    let recording = find_hud_window().is_some();
    let keep = crate::clip::running();
    match crate::panel::spoken(said, recording, keep) {
        crate::panel::Spoken::Nothing => {}
        crate::panel::Spoken::Tell(word) => {
            crate::toast::show(ui.toast, hwnd, word, Mark::None);
        }
        crate::panel::Spoken::Press(act) => {
            // "Record" said twice in quick succession must not start two recordings
            // while the recording strip is still coming up. A spoken Stop is never too
            // soon: "Dub, stop" right after "Dub, record" must stop it.
            if crate::panel::too_soon(said, ui.last_spoken_record.map(|t| t.elapsed())) {
                return;
            }
            if let crate::voice::Said::Record(length) = said {
                ui.last_spoken_record = Some(Instant::now());
                ui.state.said_length = Some(length);
            }
            // The state gets the fresh values before the press, so `press` and
            // `command` see the truth, not what the panel last opened with: a timed
            // recording that ended since then must not send its stop to nobody.
            ui.state.recording = recording;
            ui.state.keep = keep;
            if ui.open {
                press(ui, hwnd, act);
            } else {
                // The target is the window in front at this moment; the panel stays
                // closed and keeps its focus.
                let target = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
                start_or_stop(ui, hwnd, target, act);
            }
            ui.state.said_length = None;
        }
    }
}

/// Tell the panel from another thread that something waits in a list. The handle travels as
/// isize: HWND is a raw pointer and not Send.
fn notify(panel_hwnd: isize, msg: u32) {
    unsafe {
        let _ = PostMessageW(Some(HWND(panel_hwnd as *mut std::ffi::c_void)), msg, WPARAM(0), LPARAM(0));
    }
}

/// Start the listening thread: COM on this thread first, then `listen`, which pushes
/// every sentence and any error into VOICE_RESULTS and posts WM_APP_VOICE_RESULT.
fn start_listening(ui: &mut Ui, hwnd: HWND) {
    let flag = Arc::new(AtomicBool::new(false));
    ui.voice_stop = Some(Arc::clone(&flag));
    let panel_hwnd = hwnd.0 as isize;
    std::thread::spawn(move || {
        crate::record::com_init_mt();
        // Every event carries the thread's own flag, so the window can drop the events
        // of a thread that was switched off.
        let report = |event| {
            VOICE_RESULTS.lock().unwrap().push((Arc::clone(&flag), event));
            notify(panel_hwnd, WM_APP_VOICE_RESULT);
        };
        let result = crate::listen::listen(&flag, |said, _| report(Ok(said.map(|(_, said)| said))));
        if let Err(e) = result {
            report(Err(e.to_string()));
        }
    });
}

/// Start the engine detached; a thread waits for it and reports every end - a success as
/// well as a failure - then tells the panel (WM_APP_ENGINE_RESULT).
fn start_engine(panel_hwnd: isize, act: crate::panel::Act, args: Vec<String>) {
    let report = move |err: Option<String>| {
        ENGINE_RESULTS.lock().unwrap().push((act, err));
        notify(panel_hwnd, WM_APP_ENGINE_RESULT);
    };
    let mut cmd = match background_command(Stdio::piped()) {
        Ok(c) => c,
        Err(e) => {
            report(Some(format!("could not find dub itself: {e}")));
            return;
        }
    };
    let mut child = match cmd.args(&args).spawn() {
        Ok(c) => c,
        Err(e) => {
            report(Some(format!("could not start the engine: {e}")));
            return;
        }
    };
    let stderr = child.stderr.take();
    std::thread::spawn(move || {
        let last = last_line(stderr, "the engine gave no message");
        let ok = child.wait().map(|s| s.success()).unwrap_or(false);
        report(if ok { None } else { Some(last) });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paint::tests::Hidden;
    use crate::panel::{items, Act};
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_CONTEXT_UNAWARE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, MSG, PM_REMOVE};

    #[test]
    fn two_results_are_both_kept() {
        use crate::panel::Act;
        // Two engines that end together: both results stay, in the order they ended.
        ENGINE_RESULTS
            .lock()
            .unwrap()
            .push((Act::Record, Some("Error: first".to_string())));
        ENGINE_RESULTS.lock().unwrap().push((Act::Save(30), None));
        let taken = std::mem::take(&mut *ENGINE_RESULTS.lock().unwrap());
        assert_eq!(
            taken,
            vec![
                (Act::Record, Some("Error: first".to_string())),
                (Act::Save(30), None),
            ]
        );
        // Taking empties the list, so a second WM_APP finds nothing.
        assert!(ENGINE_RESULTS.lock().unwrap().is_empty());
    }

    /// The panel's procedure with a hidden window in place of the real one. The window under it
    /// and the message window are gone ones, so nothing gets the focus and nothing comes up.
    struct Panel {
        window: Hidden,
        ui: *mut Ui,
    }

    impl Panel {
        fn new(context: DPI_AWARENESS_CONTEXT) -> Panel {
            let gone = Hidden::new(context).hwnd;
            let window = Hidden::new(context);
            let ui = Ui { state: crate::panel::State::new(), target: gone, toast: gone, ..Default::default() };
            let ui = Box::into_raw(Box::new(ui));
            unsafe { SetWindowLongPtrW(window.hwnd, GWLP_USERDATA, ui as isize) };
            Panel { window, ui }
        }

        fn ui(&mut self) -> &mut Ui {
            unsafe { &mut *self.ui }
        }

        fn send(&mut self, msg: u32, wparam: usize, lparam: LPARAM) {
            unsafe { wnd_proc(self.window.hwnd, msg, WPARAM(wparam), lparam) };
        }

        fn key(&mut self, vk: VIRTUAL_KEY) {
            let place = KEYS.iter().position(|key| key.1 == vk).unwrap();
            self.send(WM_HOTKEY, KEY_ID as usize + place, LPARAM(0));
        }

        /// The middle of a button at 100 %, as Windows sends it.
        fn middle(&mut self, act: Act) -> LPARAM {
            let b = items(&self.ui().state).into_iter().find(|b| b.act == act).unwrap();
            point(b.x + b.w / 2 + 44, b.y + b.h / 2 + 44)
        }

        fn click(&mut self, act: Act) {
            let place = self.middle(act);
            self.send(WM_LBUTTONDOWN, 0, place);
            self.send(WM_LBUTTONUP, 0, place);
        }

        /// Wait for an engine's end and let the panel handle it.
        fn engine_ends(&mut self) -> (Act, Option<String>) {
            let (start, mut msg) = (Instant::now(), MSG::default());
            while !unsafe { PeekMessageW(&mut msg, Some(self.window.hwnd), WM_APP_ENGINE_RESULT, WM_APP_ENGINE_RESULT, PM_REMOVE) }.as_bool() {
                assert!(start.elapsed() < Duration::from_secs(20), "the panel was not told");
                std::thread::sleep(Duration::from_millis(5));
            }
            let results = ENGINE_RESULTS.lock().unwrap().clone();
            assert_eq!(results.len(), 1, "one engine, one end");
            self.send(msg.message, msg.wParam.0, msg.lParam);
            assert!(ENGINE_RESULTS.lock().unwrap().is_empty());
            results.into_iter().next().unwrap()
        }
    }

    // `Drop` alone is what is open below the bar.
    impl std::ops::Drop for Panel {
        fn drop(&mut self) {
            unsafe { drop(Box::from_raw(self.ui)) };
        }
    }

    fn point(x: i32, y: i32) -> LPARAM {
        LPARAM(((y as u16 as isize) << 16) | (x as u16 as isize))
    }

    /// Run a test in a process of its own, with a %TEMP% of its own: it needs the lists the
    /// threads write to for itself, and must not see the files of a Dub that runs.
    fn alone(name: &str, test: impl FnOnce()) {
        if std::env::var_os("DUB_TEST_ALONE").is_some() {
            return test();
        }
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let temp = std::env::temp_dir().join(format!("dub-test-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&temp).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("panel_window::tests::{name}"), "--nocapture"])
            .env("DUB_TEST_ALONE", "1")
            .env("TEMP", &temp)
            .env("TMP", &temp)
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let _ = std::fs::remove_dir_all(&temp);
        let out = out.unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}\n{}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn the_last_error_line_of_an_engine_is_told() {
        const NAME: &str = "the_last_error_line_of_an_engine_is_told";
        // The engine is this program again: it says something and ends.
        if let Ok(how) = std::env::var("DUB_TEST_ENGINE") {
            use std::io::Write;
            let (text, code) = match how.as_str() {
                "fails" => ("a warning\nError: not this one\nError: the window was closed\n", 1),
                "fails without a word" => ("", 1),
                _ => ("Error: only a warning\n", 0),
            };
            let _ = std::io::stderr().write_all(text.as_bytes());
            std::process::exit(code);
        }
        alone(NAME, || {
            let mut p = Panel::new(DPI_AWARENESS_CONTEXT_UNAWARE);
            for (how, told) in [("works", None), ("fails", Some("Error: the window was closed")),
                ("fails without a word", Some("the engine gave no message"))] {
                std::env::set_var("DUB_TEST_ENGINE", how);
                let args = vec!["--exact".to_string(), format!("panel_window::tests::{NAME}"), "--nocapture".to_string()];
                start_engine(p.window.hwnd.0 as isize, Act::Save(30), args);
                assert_eq!(p.engine_ends(), (Act::Save(30), told.map(String::from)), "{how}");
                // The panel was closed: the next opening shows the error once more.
                assert_eq!(p.ui().parked.take().as_deref(), told, "{how}");
            }
            // While the panel is open the message has been seen.
            p.ui().open = true;
            ENGINE_RESULTS.lock().unwrap().push((Act::Shot, Some("Error: seen".into())));
            p.send(WM_APP_ENGINE_RESULT, 0, LPARAM(0));
            assert_eq!(p.ui().parked, None);
        });
    }

    #[test]
    fn background_recording_by_hand_follows_its_recorder() {
        alone("background_recording_by_hand_follows_its_recorder", || {
            let mut p = Panel::new(DPI_AWARENESS_CONTEXT_UNAWARE);
            let game = Hidden::new(DPI_AWARENESS_CONTEXT_UNAWARE);
            let kept = Some((game.hwnd, std::process::id()));
            let look = |p: &mut Panel| p.send(WM_TIMER, TIMER_GAME, LPARAM(0));
            (p.ui().state.auto, p.ui().state.manual, p.ui().by_hand) = (false, true, Some(game.hwnd));

            // It starts once, where it was turned on. The engine is this test program here, which
            // does not know `--hwnd` and fails.
            look(&mut p);
            assert!(p.ui().changing && p.ui().by_hand.is_none());
            assert_eq!(p.ui().kept, kept);
            look(&mut p);
            let (act, error) = p.engine_ends();
            assert!(act == Act::Keep && error.is_some());
            assert!(!p.ui().changing && !p.ui().state.keep);
            assert_eq!((p.ui().kept, p.ui().refused), (None, game.hwnd));
            // It does not run, so the switch goes off again, and nothing else starts.
            look(&mut p);
            assert!(!p.ui().state.manual && !p.ui().changing);

            // The recorder runs: the panel sees it, and leaves it alone while it is wanted.
            std::fs::create_dir_all(crate::clip::control_dir()).unwrap();
            let _held = crate::clip::hold_pid(&crate::clip::pid_path()).unwrap();
            (p.ui().state.manual, p.ui().kept, p.ui().refused) = (true, kept, HWND::default());
            look(&mut p);
            assert!(p.ui().state.keep && p.ui().state.manual && !p.ui().changing);
            assert_eq!(p.ui().kept, kept);
            // An error while it still runs does not forget its window.
            p.ui().changing = true;
            ENGINE_RESULTS.lock().unwrap().push((Act::Keep, Some("Error: no answer".into())));
            p.send(WM_APP_ENGINE_RESULT, 0, LPARAM(0));
            assert!(p.ui().state.keep && !p.ui().changing);
            assert_eq!((p.ui().kept, p.ui().refused), (kept, HWND::default()));
            // One that somebody else started is not Dub's to end.
            (p.ui().state.manual, p.ui().kept) = (false, None);
            look(&mut p);
            assert!(p.ui().state.keep && !p.ui().changing);
            assert!(ENGINE_RESULTS.lock().unwrap().is_empty());
        });
    }

    #[test]
    fn the_sound_comes_back_when_dub_ends() {
        alone("the_sound_comes_back_when_dub_ends", || {
            let off = || crate::clip::sound_off(&crate::clip::control_dir());
            let mut p = Panel::new(DPI_AWARENESS_CONTEXT_UNAWARE);
            p.click(Act::Sound);
            assert!(off() && !p.ui().state.sound);
            p.click(Act::Sound);
            assert!(!off() && p.ui().state.sound);
            p.click(Act::Sound);
            assert!(off());
            p.send(WM_DESTROY, 0, LPARAM(0));
            assert!(!off());
        });
    }

    #[test]
    fn a_microphone_that_fails_turns_voice_off() {
        alone("a_microphone_that_fails_turns_voice_off", || {
            let mut p = Panel::new(DPI_AWARENESS_CONTEXT_UNAWARE);
            let (old, now) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(false)));
            p.ui().state.voice = true;
            p.ui().voice_stop = Some(Arc::clone(&now));
            // Voice was off and on again: what the old thread still sends does nothing.
            let record = Some(crate::voice::Said::Record(Some(60)));
            VOICE_RESULTS.lock().unwrap().extend([
                (Arc::clone(&old), Ok(record)),
                (old, Err("Error: the old one".into())),
            ]);
            p.send(WM_APP_VOICE_RESULT, 0, LPARAM(0));
            assert!(p.ui().state.voice && p.ui().voice_stop.is_some() && p.ui().last_spoken_record.is_none());
            assert_eq!(p.ui().parked, None);
            // The one that listens now fails: the button goes dark and the microphone is let go.
            VOICE_RESULTS.lock().unwrap().push((Arc::clone(&now), Err("Error: no microphone".into())));
            p.send(WM_APP_VOICE_RESULT, 0, LPARAM(0));
            assert!(!p.ui().state.voice && p.ui().voice_stop.is_none() && now.load(Ordering::Relaxed));
            assert_eq!(p.ui().parked.as_deref(), Some("Error: no microphone"));
            assert!(VOICE_RESULTS.lock().unwrap().is_empty());
        });
    }

    #[test]
    fn the_mouse_is_measured_from_the_bar() {
        let p = Panel::new(DPI_AWARENESS_CONTEXT_UNAWARE);
        let at = |x, y| unsafe { mouse_pos(p.window.hwnd, point(x, y)) };
        assert_eq!(at(44, 44), (0, 0));
        assert_eq!(at(0, 0), (-44, -44));
        // Left of and above the window, while a slider is dragged.
        assert_eq!(at(-10, -300), (-54, -344));
        drop(p);
        // On this screen as it is: every unit is found again from its pixel.
        let p = Panel::new(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let dpi = unsafe { GetDpiForWindow(p.window.hwnd) }.max(96) as i32;
        let pixel = |unit: i32| ((unit + 44) * dpi + 95) / 96;
        for unit in -44..700 {
            assert_eq!(unsafe { mouse_pos(p.window.hwnd, point(pixel(unit), pixel(30))) }, (unit, 30), "at {dpi} dpi");
        }
    }

    #[test]
    fn a_click_presses_and_a_drag_does_not() {
        let mut p = Panel::new(DPI_AWARENESS_CONTEXT_UNAWARE);
        let over = p.middle(Act::Shot);
        p.send(WM_MOUSEMOVE, 0, over);
        assert_eq!(p.ui().state.hover, Some(Act::Shot));
        p.send(WM_MOUSELEAVE, 0, LPARAM(0));
        assert_eq!(p.ui().state.hover, None);

        p.click(Act::Open(Drop::Length));
        assert_eq!(p.ui().state.drop, Some(Drop::Length));
        p.click(Act::Length(2));
        assert_eq!((p.ui().state.drop, p.ui().state.length), (None, 2));

        // A drag that has left its slider and ends on a button: not lit, not pressed.
        p.ui().state.rows = vec![crate::audio::Row { name: "x".into(), volume: 50, muted: false, pids: vec![1] }];
        p.ui().drag = Some(0);
        let x = (0..crate::panel::PANEL_W).find(|&x| crate::panel::volume_at(x) == 50).unwrap();
        let place = point(x + 44, 30 + 44);
        assert_eq!(crate::panel::hit(x, 30, &p.ui().state), Some(Act::Open(Drop::Volume)));
        p.send(WM_MOUSEMOVE, 0, place);
        assert_eq!((p.ui().state.hover, p.ui().drag), (None, Some(0)));
        p.send(WM_LBUTTONUP, 0, place);
        assert_eq!((p.ui().state.drop, p.ui().drag), (None, None));
        // Another window takes the mouse: the drag is over.
        p.ui().drag = Some(0);
        p.send(WM_CAPTURECHANGED, 0, LPARAM(0));
        assert_eq!(p.ui().drag, None);

        // On the bar a press keeps the panel, on the shadow it closes it.
        p.ui().open = true;
        p.send(WM_LBUTTONDOWN, 0, point(50, 60));
        assert!(p.ui().open);
        p.send(WM_LBUTTONDOWN, 0, point(30, 60));
        assert!(!p.ui().open);
    }

    #[test]
    fn the_keys_work_the_open_panel() {
        let mut p = Panel::new(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // Closed: a key that still arrives does nothing.
        p.key(VK_RIGHT);
        assert_eq!(p.ui().state.focus, None);

        (p.ui().open, p.ui().place) = (true, (30, 40));
        // The window has the size of what it shows, and stays where it is.
        let fits = |p: &mut Panel| {
            let dpi = unsafe { GetDpiForWindow(p.window.hwnd) }.max(96);
            let shown = crate::panel::picture(dpi, &p.ui().state).unwrap();
            assert_eq!(p.window.place(), (30, 40, shown.w, shown.h));
        };
        for (vk, focus) in [(VK_TAB, Act::Record), (VK_RIGHT, Act::Open(Drop::Save)), (VK_LEFT, Act::Record), (VK_LEFT, Act::Open(Drop::Settings))] {
            p.key(vk);
            assert_eq!(p.ui().state.focus, Some(focus));
        }
        fits(&mut p);

        // Enter presses the button the outline is on; when that button goes, so does the outline.
        p.ui().state.focus = Some(Act::Open(Drop::Length));
        p.key(VK_RETURN);
        assert_eq!((p.ui().state.drop, p.ui().state.focus), (Some(Drop::Length), Some(Act::Open(Drop::Length))));
        fits(&mut p);
        p.ui().state.focus = Some(Act::Length(2));
        p.key(VK_RETURN);
        assert_eq!((p.ui().state.length, p.ui().state.drop, p.ui().state.focus), (2, None, None));
        fits(&mut p);

        // Numbers that are not the panel's own do nothing.
        for id in [0, 0xB1, KEY_ID as usize + KEYS.len()] {
            p.send(WM_HOTKEY, id, LPARAM(0));
            assert!(p.ui().open && p.ui().state.focus.is_none(), "{id:#x}");
        }
        // Escape closes what is open below the bar first, then the panel.
        (p.ui().state.drop, p.ui().state.focus) = (Some(Drop::Voice), Some(Act::Voice));
        p.key(VK_ESCAPE);
        assert_eq!((p.ui().open, p.ui().state.drop, p.ui().state.focus), (true, None, None));
        p.key(VK_ESCAPE);
        assert!(!p.ui().open);
        // The combination that opens it closes it too.
        p.ui().open = true;
        p.send(WM_HOTKEY, HOTKEY_PANEL as usize, LPARAM(0));
        assert!(!p.ui().open);
    }

    #[test]
    fn the_setting_is_remembered_next_to_the_program() {
        // Another name or place, and Dub would forget that background recording was turned off.
        let file = auto_off_file();
        assert_eq!(file.parent(), std::env::current_exe().unwrap().parent());
        assert_eq!(file.file_name().unwrap(), "background-recording.off");
    }
}

//! dub - the core of Xbox Game Bar without the UWP bloat.
//!
//! Window capture (Windows.Graphics.Capture), clip recording (H.264/AAC MP4 via
//! Media Foundation), system-audio loopback (WASAPI), the audio mixer (Core Audio),
//! a REC overlay + global hotkeys, and the Game DVR registry settings.
mod audio;
mod capture;
mod clip;
mod clip_daemon;
mod clip_recorder;
mod d3d;
mod gamedvr;
mod hud;
mod join;
mod listen;
mod mf;
mod model;
mod paint;
mod panel;
mod panel_window;
mod record;
mod toast;
mod voice;
mod wasapi;
mod winlist;

use clap::{Parser, Subcommand};
use clip_daemon::ClipCmd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::IsWindow;

/// The stop flag of the currently-running recording, so the HUD hotkey can stop it.
static ACTIVE_STOP: std::sync::Mutex<Option<Arc<AtomicBool>>> = std::sync::Mutex::new(None);
/// Set once `cmd_record`'s `run()` has finalized the file, so the console-close handler knows
/// it may let the process go instead of dying mid-write.
static ACTIVE_DONE: AtomicBool = AtomicBool::new(false);

#[derive(Parser)]
#[command(name = "dub", version, about = "Dub - the core of Xbox Game Bar: window capture, clip recording, audio control")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Record a window to an MP4 (video + system audio). Win+Alt+R or F9 to stop.
    Record {
        /// Window title substring; defaults to the foreground window
        #[arg(short, long)]
        window: Option<String>,
        /// Output MP4 path; defaults to %USERPROFILE%\Videos\Dub\
        #[arg(short, long)]
        out: Option<String>,
        /// Turn off system audio capture (WASAPI loopback)
        #[arg(long)]
        no_audio: bool,
        /// Don't show the REC overlay / hotkeys
        #[arg(long)]
        no_hud: bool,
        /// Capture frame rate
        #[arg(long, default_value_t = 30)]
        fps: u32,
        /// Stop automatically after N seconds; 300 is the most, and what it is without this
        #[arg(long)]
        seconds: Option<u64>,
        /// Internal: the handle of the window the panel chose, so there is no 3 s wait.
        #[arg(long, hide = true)]
        hwnd: Option<isize>,
    },
    /// Rolling background clip capture ("record that moment")
    Clip {
        #[command(subcommand)]
        action: ClipCmd,
    },
    /// Audio device + per-app volume (the Game Bar audio widget)
    Audio {
        #[command(subcommand)]
        action: AudioCmd,
    },
    /// List capturable windows
    Windows,
    /// Screenshot a window to PNG
    Screenshot {
        /// Part of the window's title; without it, the window in front
        #[arg(short, long)]
        window: Option<String>,
        /// The PNG's path; without it, screenshot_<time>.png in Videos\Dub
        #[arg(short, long)]
        out: Option<String>,
        /// Internal: the handle of the window the panel chose, so there is no 3 s wait.
        #[arg(long, hide = true)]
        hwnd: Option<isize>,
    },
    /// Game DVR settings (HKCU registry)
    Settings {
        #[command(subcommand)]
        action: SettingsCmd,
    },
    /// The Dub panel: Ctrl+Alt+D over the game
    Panel {
        /// Close the running panel
        #[arg(long)]
        stop: bool,
        /// Internal: the panel window itself
        #[arg(long, hide = true)]
        run: bool,
    },
    /// Hear a WAV file or the microphone and print the command it means
    Voice {
        /// The WAV file: 16 kHz, mono, 16 bit
        #[arg(long, conflicts_with = "listen")]
        file: Option<String>,
        /// Listen to the microphone until Ctrl+C ends it
        #[arg(long, conflicts_with = "file")]
        listen: bool,
    },
}

#[derive(Subcommand)]
enum AudioCmd {
    /// List render devices
    List,
    /// Set the default device's master volume (0-100)
    Set { volume: f32 },
    /// Mute the default device
    Mute,
    /// Unmute the default device
    Unmute,
    /// Live peak meter (Ctrl+C to stop)
    Meter,
    /// List audio sessions (per-app)
    Sessions,
    /// Set one app session's volume by index (from `sessions`)
    AppVolume { index: i32, volume: f32 },
}

#[derive(Subcommand)]
enum SettingsCmd {
    /// Dump all Game DVR settings
    Show,
    /// Read one setting
    Get { key: String },
    /// Write a DWORD setting
    Set { key: String, value: u32 },
}

/// The path without `--out`: `<kind>_<seconds since 1970>.<ext>` in the videos folder, which is made here.
fn default_out(kind: &str, ext: &str) -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let dir = clip::videos_dir();
    std::fs::create_dir_all(&dir).ok();
    dir.join(format!("{kind}_{secs}.{ext}")).to_string_lossy().into_owned()
}

fn main() -> anyhow::Result<()> {
    // Tell Windows this process handles display scaling, so the screen metrics below and
    // the capture surface both count real pixels. Without this the program is handed scaled
    // pixels while the capture surface counts real ones, and a pool sized from the metrics
    // is too small for a large window. Best effort: on failure the resize bug returns.
    if let Err(e) = unsafe {
        windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        )
    } {
        eprintln!("SetProcessDpiAwarenessContext failed: {e}");
    }
    // STA on the main thread: WinRT activation + the HUD.
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
        )
        .ok();
    }
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Record {
            window,
            out,
            no_audio,
            no_hud,
            fps,
            seconds,
            hwnd,
        } => cmd_record(window, out, !no_audio, no_hud, fps, seconds, hwnd),
        Cmd::Clip { action } => clip_daemon::cmd_clip(action),
        Cmd::Audio { action } => cmd_audio(action),
        Cmd::Windows => cmd_windows(),
        Cmd::Screenshot { window, out, hwnd } => cmd_screenshot(window, out, hwnd),
        Cmd::Settings { action } => cmd_settings(action),
        Cmd::Panel { stop, run } => panel_window::cmd_panel(stop, run),
        Cmd::Voice { file, listen } => cmd_voice(file.as_deref(), listen),
    }
}

/// `dub voice --file X.wav`: the command the file holds, or
/// "no command". `--listen` takes the microphone instead and does the same for every
/// sentence it finds, until Ctrl+C.
fn cmd_voice(file: Option<&str>, listen: bool) -> anyhow::Result<()> {
    let Some(file) = file else {
        if !listen {
            anyhow::bail!("give one of --file or --listen");
        }
        return cmd_listen();
    };
    let path = std::path::Path::new(file);
    let samples = crate::voice::read_wav(path)?;
    match crate::model::Model::new().hear(&samples) {
        Some((text, said)) => println!("heard: {text}\ncommand: {said:?}"),
        None => println!("no command"),
    }
    Ok(())
}

/// `dub voice --listen`: the microphone's endless sound, cut into sentences, each one
/// heard and printed. Nothing is saved to a file. The loop lives in `listen.rs`, the
/// same one the panel's Voice button runs.
fn cmd_listen() -> anyhow::Result<()> {
    crate::listen::listen(&std::sync::atomic::AtomicBool::new(false), |said, ms| match said {
        Some((text, said)) => println!("{text} -> {said:?} ({ms} ms)"),
        None => println!("no command ({ms} ms)"),
    })
}

/// Pick the window to record. With an explicit handle, use it (no wait). With `-w`, find it by
/// title. Without either, wait a moment so the user can switch to the window, then take whatever
/// is in front.
pub(crate) fn resolve_hwnd(window: Option<&str>, hwnd: Option<isize>) -> anyhow::Result<(HWND, String)> {
    // An explicit handle (the panel knows the exact window, and titles can repeat): no wait,
    // but the window must still be there.
    if let Some(h) = hwnd {
        let hw = HWND(h as *mut std::ffi::c_void);
        if unsafe { IsWindow(Some(hw)) }.as_bool() {
            return Ok((hw, winlist::display_name(hw)));
        }
        anyhow::bail!("the window was closed");
    }
    match window {
        Some(n) => {
            let hwnd = winlist::find_window(n)
                .ok_or_else(|| anyhow::anyhow!("no window matching '{}'", n))?;
            Ok((hwnd, winlist::display_name(hwnd)))
        }
        // Without -w the terminal that typed the command is in front, so leave time to switch
        // to the right window, then take whatever is in front then.
        None => {
            println!("switch to the window you want: 3 s");
            std::thread::sleep(Duration::from_secs(3));
            let hwnd = winlist::foreground_window()
                .ok_or_else(|| anyhow::anyhow!("no window in front after the wait"))?;
            Ok((hwnd, winlist::display_name(hwnd)))
        }
    }
}

/// The same for a recording or a screenshot. Only `clip start` takes a minimized window too.
fn resolve_visible(window: Option<&str>, hwnd: Option<isize>) -> anyhow::Result<(HWND, String)> {
    let (hwnd, title) = resolve_hwnd(window, hwnd)?;
    // Windows gives no picture of a minimized window, so refuse instead of making a useless file.
    // dub doesn't bring the window back itself: it doesn't touch other programs' windows.
    if winlist::is_minimized(hwnd) {
        let name = window.unwrap_or(&title);
        anyhow::bail!("the window \"{name}\" is minimized - bring it back first");
    }
    Ok((hwnd, title))
}

/// Called by the HUD for Win+Alt+R, for F9 and when its strip is closed: stop the active recording.
fn toggle_record_from_hud() {
    if let Some(stop) = ACTIVE_STOP.lock().unwrap().as_ref() {
        stop.store(true, Ordering::Relaxed);
    }
}

/// Ctrl+C / console close: ask the active recording to finish cleanly so the
/// MP4 gets finalized instead of being left truncated.
unsafe extern "system" fn ctrl_handler(ctrl_type: u32) -> windows::core::BOOL {
    // Clone the stop flag out so the mutex is not held while waiting below.
    let stop = ACTIVE_STOP.lock().unwrap().clone();
    if let Some(stop) = stop {
        stop.store(true, Ordering::Relaxed);
        // CTRL_CLOSE_EVENT: the system terminates the process as soon as this handler returns,
        // so block here - in this handler's own thread - until cmd_record has finalized the
        // file, instead of letting the process die mid-write. Bounded well under the 5000 ms
        // timeout so a slow or failed finalize still ends the program. Ctrl+C needs no wait:
        // the process keeps running and cmd_record finalizes and prints "saved" as usual.
        if ctrl_type == windows::Win32::System::Console::CTRL_CLOSE_EVENT {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(4500);
            while !ACTIVE_DONE.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }
    windows::core::BOOL(1)
}

fn cmd_record(
    window: Option<String>,
    out: Option<String>,
    with_audio: bool,
    no_hud: bool,
    fps: u32,
    seconds: Option<u64>,
    hwnd: Option<isize>,
) -> anyhow::Result<()> {
    let (hwnd, title) = resolve_visible(window.as_deref(), hwnd)?;
    let out = out.unwrap_or_else(|| default_out("rec", "mp4"));
    if let Some(parent) = std::path::Path::new(&out).parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut recorder = record::Recorder::new(hwnd, &out, with_audio, fps)?;
    let stop = recorder.stop_handle();
    // Clear the done-flag before the stop-flag, so a handler that sees an active recording
    // never reads a stale "done" from an earlier one.
    ACTIVE_DONE.store(false, Ordering::Release);
    *ACTIVE_STOP.lock().unwrap() = Some(stop.clone());

    // Ctrl+C should finish (and finalize) the file, not kill it.
    unsafe {
        windows::Win32::System::Console::SetConsoleCtrlHandler(Some(ctrl_handler), true).ok();
    }
    // Every recording ends by itself: after the length asked for, and at MAX_SECONDS at the latest.
    let secs = record::length(seconds);
    let stop2 = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(secs));
        stop2.store(true, Ordering::Relaxed);
    });

    if !no_hud {
        std::thread::spawn(|| hud::hud_thread());
        println!("recording {} -> {}", title, out);
    } else {
        println!("recording {} -> {} (Ctrl+C to stop)", title, out);
    }

    let run_result = recorder.run(None);
    // run() has finalized the file by the time it returns - the writer thread finalizes even
    // after a failed write - so tell the console-close handler it may let the process go.
    ACTIVE_DONE.store(true, Ordering::Release);

    *ACTIVE_STOP.lock().unwrap() = None;
    let gaps = run_result?;
    let gap_msg = record::format_gaps(&gaps);
    if gap_msg.is_empty() {
        println!("saved {}", out);
    } else {
        println!("saved {} - {}", out, gap_msg);
    }
    Ok(())
}

fn cmd_audio(action: AudioCmd) -> anyhow::Result<()> {
    match action {
        AudioCmd::List => audio::list_devices()?,
        AudioCmd::Set { volume } => audio::set_volume(volume)?,
        AudioCmd::Mute => audio::set_mute(true)?,
        AudioCmd::Unmute => audio::set_mute(false)?,
        AudioCmd::Meter => audio::meter()?,
        AudioCmd::Sessions => audio::list_sessions()?,
        AudioCmd::AppVolume { index, volume } => audio::set_app_volume(index, volume)?,
    }
    Ok(())
}

fn cmd_windows() -> anyhow::Result<()> {
    for w in winlist::list_windows() {
        println!("{:<8} {}", w.pid, w.title);
    }
    Ok(())
}

fn cmd_screenshot(window: Option<String>, out: Option<String>, hwnd: Option<isize>) -> anyhow::Result<()> {
    let (hwnd, _) = resolve_visible(window.as_deref(), hwnd)?;
    let gpu = d3d::create_gpu()?;
    let source = capture::CaptureSource::for_window(hwnd, &gpu.device)?;
    // `for_window` no longer starts the capture, so the screenshot starts it itself.
    source.start()?;
    let (bgra, w, h) = capture::grab_frame_bgra(&source, &gpu)?;
    // WGC gives BGRA; PNG wants RGBA -> swap the outer two channels.
    let mut rgba = bgra;
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let out = out.unwrap_or_else(|| default_out("screenshot", "png"));
    image::save_buffer(&out, &rgba, w, h, image::ColorType::Rgba8)?;
    println!("saved {} ({}x{})", out, w, h);
    Ok(())
}

fn cmd_settings(action: SettingsCmd) -> anyhow::Result<()> {
    match action {
        SettingsCmd::Show => gamedvr::show(),
        SettingsCmd::Get { key } => match gamedvr::get(&key)? {
            Some(v) => println!("{} = {}", key, v),
            None => println!("{} = (unset)", key),
        },
        SettingsCmd::Set { key, value } => {
            gamedvr::set(&key, value)?;
            println!("set {} = {}", key, value);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// `dub audio mute` mutes and `dub audio unmute` unmutes: they are their own commands,
    /// not one command with a flag that is false when it is left off.
    #[test]
    fn mute_and_unmute_are_their_own_commands() {
        match Cli::parse_from(["dub", "audio", "mute"]).cmd {
            Cmd::Audio { action: AudioCmd::Mute } => {}
            _ => panic!("`audio mute` must parse as Mute"),
        }
        match Cli::parse_from(["dub", "audio", "unmute"]).cmd {
            Cmd::Audio { action: AudioCmd::Unmute } => {}
            _ => panic!("`audio unmute` must parse as Unmute"),
        }
    }

    /// Every command and option as one line: names, short names, values, defaults, help text
    /// and what is hidden, in the order `--help` shows them.
    fn describe(cmd: &clap::Command, path: &str, out: &mut Vec<String>) {
        out.push(if cmd.is_hide_set() {
            format!("{path} (hidden)")
        } else {
            format!("{path}: {}", cmd.get_about().map(|a| a.to_string()).unwrap_or_default())
        });
        for arg in cmd.get_arguments() {
            let mut line = match arg.get_long() {
                Some(long) => format!("{path} --{long}"),
                None => format!("{path} <{}>", arg.get_id()),
            };
            if let Some(short) = arg.get_short() {
                line.push_str(&format!(" -{short}"));
            }
            if arg.get_action().takes_values() && arg.get_long().is_some() {
                line.push_str(" <value>");
            }
            for default in arg.get_default_values() {
                line.push_str(&format!(" ={}", default.to_string_lossy()));
            }
            if arg.is_required_set() {
                line.push_str(" required");
            }
            if arg.is_hide_set() {
                line.push_str(" (hidden)");
            } else if let Some(help) = arg.get_help() {
                line.push_str(&format!(": {help}"));
            }
            out.push(line);
        }
        for sub in cmd.get_subcommands() {
            describe(sub, &format!("{path} {}", sub.get_name()), out);
        }
    }

    /// The whole command line, so that merging options or commands cannot rename, reorder or
    /// lose one, nor change a default or its help.
    #[test]
    fn the_command_line_stays_as_it_is() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        assert_eq!(cmd.get_version(), Some(env!("CARGO_PKG_VERSION")));
        let mut lines = Vec::new();
        describe(&cmd, "dub", &mut lines);
        let expected = r#"
dub: Dub - the core of Xbox Game Bar: window capture, clip recording, audio control
dub record: Record a window to an MP4 (video + system audio). Win+Alt+R or F9 to stop
dub record --window -w <value>: Window title substring; defaults to the foreground window
dub record --out -o <value>: Output MP4 path; defaults to %USERPROFILE%\Videos\Dub\
dub record --no-audio: Turn off system audio capture (WASAPI loopback)
dub record --no-hud: Don't show the REC overlay / hotkeys
dub record --fps <value> =30: Capture frame rate
dub record --seconds <value>: Stop automatically after N seconds; 300 is the most, and what it is without this
dub record --hwnd <value> (hidden)
dub clip: Rolling background clip capture ("record that moment")
dub clip start: Start the background clip daemon
dub clip start --window -w <value>: Part of the window's title; without it, the window in front
dub clip start --hwnd <value> (hidden)
dub clip start --segment <value> =10: Seconds per segment, 60 at most
dub clip start --buffer <value> =120: Keep this many seconds of history, 120 at most
dub clip stop: Stop the clip daemon
dub clip save: Save the buffered clips to Videos\Dub
dub clip save --name <value>: The file's name; without it, clip_<time>.mp4 in Videos\Dub
dub clip save --seconds <value>: Only the last this many seconds; without it, everything kept
dub clip daemon (hidden)
dub clip daemon --window -w <value>
dub clip daemon --hwnd <value> (hidden)
dub clip daemon --segment <value> =10
dub clip daemon --buffer <value> =120
dub audio: Audio device + per-app volume (the Game Bar audio widget)
dub audio list: List render devices
dub audio set: Set the default device's master volume (0-100)
dub audio set <volume> required
dub audio mute: Mute the default device
dub audio unmute: Unmute the default device
dub audio meter: Live peak meter (Ctrl+C to stop)
dub audio sessions: List audio sessions (per-app)
dub audio app-volume: Set one app session's volume by index (from `sessions`)
dub audio app-volume <index> required
dub audio app-volume <volume> required
dub windows: List capturable windows
dub screenshot: Screenshot a window to PNG
dub screenshot --window -w <value>: Part of the window's title; without it, the window in front
dub screenshot --out -o <value>: The PNG's path; without it, screenshot_<time>.png in Videos\Dub
dub screenshot --hwnd <value> (hidden)
dub settings: Game DVR settings (HKCU registry)
dub settings show: Dump all Game DVR settings
dub settings get: Read one setting
dub settings get <key> required
dub settings set: Write a DWORD setting
dub settings set <key> required
dub settings set <value> required
dub panel: The Dub panel: Ctrl+Alt+D over the game
dub panel --stop: Close the running panel
dub panel --run (hidden)
dub voice: Hear a WAV file or the microphone and print the command it means
dub voice --file <value>: The WAV file: 16 kHz, mono, 16 bit
dub voice --listen: Listen to the microphone until Ctrl+C ends it
"#;
        // Line by line, so a failure names the line that changed.
        for (i, (got, want)) in lines.iter().zip(expected.trim().lines()).enumerate() {
            assert_eq!(got, want, "line {}", i + 1);
        }
        assert_eq!(lines.len(), expected.trim().lines().count());
    }

    /// The panel starts the engine as its own program with these arguments. If the parser no
    /// longer took one of them, a button would do nothing but show an error over the game.
    #[test]
    fn the_parser_takes_what_the_panel_and_the_recorder_pass() {
        use crate::panel::{Act, State, command, keep_command};
        let parse = |args: Vec<String>| {
            let line = args.join(" ");
            match Cli::try_parse_from(std::iter::once("dub".to_string()).chain(args)) {
                Ok(cli) => cli.cmd,
                Err(e) => panic!("`dub {line}` is refused: {e}"),
            }
        };
        let mut s = State::new();
        match parse(command(Act::Record, &s, 123).unwrap()) {
            Cmd::Record { window: None, out: None, no_audio: false, no_hud: false, fps: 30, seconds: Some(60), hwnd: Some(123) } => {}
            _ => panic!("Record means something else"),
        }
        s.sound = false;
        s.said_length = Some(None);
        match parse(command(Act::Record, &s, 123).unwrap()) {
            Cmd::Record { no_audio: true, no_hud: false, seconds: None, hwnd: Some(123), .. } => {}
            _ => panic!("Record without sound or length means something else"),
        }
        match parse(command(Act::Save(30), &s, 123).unwrap()) {
            Cmd::Clip { action: ClipCmd::Save { name: None, seconds: Some(30) } } => {}
            _ => panic!("Save means something else"),
        }
        match parse(command(Act::Shot, &s, 123).unwrap()) {
            Cmd::Screenshot { window: None, out: None, hwnd: Some(123) } => {}
            _ => panic!("Shot means something else"),
        }
        match parse(keep_command(Some(123))) {
            Cmd::Clip { action: ClipCmd::Start { window: None, hwnd: Some(123), segment: 10, buffer: 120 } } => {}
            _ => panic!("background recording on means something else"),
        }
        match parse(keep_command(None)) {
            Cmd::Clip { action: ClipCmd::Stop } => {}
            _ => panic!("background recording off means something else"),
        }

        // These two lists are built inside `cmd_panel` and `cmd_clip`, so they are repeated here.
        let words = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
        match parse(words("panel --run")) {
            Cmd::Panel { stop: false, run: true } => {}
            _ => panic!("`panel --run` means something else"),
        }
        match parse(words("clip daemon --window Halo --hwnd 123 --segment 5 --buffer 60")) {
            Cmd::Clip { action: ClipCmd::Daemon { window: Some(w), hwnd: Some(123), segment: 5, buffer: 60 } } => {
                assert_eq!(w, "Halo");
            }
            _ => panic!("`clip daemon` means something else"),
        }
    }

    /// Wrong lines are refused by the parser, before anything is recorded or changed.
    #[test]
    fn wrong_command_lines_are_refused() {
        for line in [
            "dub",
            "dub clip",
            "dub audio",
            "dub settings",
            "dub panel --run x",
            "dub audio set",
            "dub audio set loud",
            "dub audio app-volume 2",
            "dub settings set GameDVR_Enabled",
            "dub settings set GameDVR_Enabled -1",
            "dub record --fps x",
            "dub record --seconds -5",
        ] {
            assert!(Cli::try_parse_from(line.split(' ')).is_err(), "`{line}` was accepted");
        }
        let both = Cli::try_parse_from(["dub", "voice", "--file", "a.wav", "--listen"]).err();
        assert_eq!(both.map(|e| e.kind()), Some(clap::error::ErrorKind::ArgumentConflict));
        // The parser lets `dub voice` alone through; the command itself asks for one of the two.
        assert_eq!(cmd_voice(None, false).unwrap_err().to_string(), "give one of --file or --listen");
    }

    #[test]
    fn a_window_that_is_not_there_is_an_error() {
        let err = |window, hwnd| resolve_hwnd(window, hwnd).unwrap_err().to_string();
        // 0 is never a window. The handle goes before the title and does not wait 3 s.
        assert_eq!(err(None, Some(0)), "the window was closed");
        assert_eq!(err(Some("no such window 7f3a91"), Some(0)), "the window was closed");
        assert_eq!(err(Some("no such window 7f3a91"), None), "no window matching 'no such window 7f3a91'");
    }

    /// The two hotkeys, Ctrl+C and closing the console all end the running recording, and only
    /// closing the console waits for the file: Windows ends the program when that call returns.
    /// One test, because the two statics are shared.
    #[test]
    fn every_way_to_stop_reaches_the_recording_and_closing_waits_for_the_file() {
        use std::time::Instant;
        use windows::Win32::System::Console::{CTRL_C_EVENT, CTRL_CLOSE_EVENT};
        let short = Duration::from_secs(2);

        // Nothing is recording: nothing to wait for.
        ACTIVE_DONE.store(false, Ordering::Release);
        let t = Instant::now();
        assert!(unsafe { ctrl_handler(CTRL_CLOSE_EVENT) }.as_bool());
        assert!(t.elapsed() < short, "closing waited although nothing was recording");

        let stop = Arc::new(AtomicBool::new(false));
        *ACTIVE_STOP.lock().unwrap() = Some(stop.clone());
        toggle_record_from_hud();
        assert!(stop.swap(false, Ordering::Relaxed), "Win+Alt+R did not stop the recording");
        toggle_record_from_hud();
        assert!(stop.swap(false, Ordering::Relaxed), "F9 did not stop the recording");

        let t = Instant::now();
        assert!(unsafe { ctrl_handler(CTRL_C_EVENT) }.as_bool());
        assert!(t.elapsed() < short, "Ctrl+C waited");
        assert!(stop.swap(false, Ordering::Relaxed), "Ctrl+C did not stop the recording");

        // A recording that needs 200 ms after the stop to finish its file.
        let seen = stop.clone();
        let recording = std::thread::spawn(move || {
            while !seen.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(200));
            ACTIVE_DONE.store(true, Ordering::Release);
        });
        assert!(unsafe { ctrl_handler(CTRL_CLOSE_EVENT) }.as_bool());
        assert!(ACTIVE_DONE.load(Ordering::Acquire), "closing did not wait for the file");
        recording.join().unwrap();
        *ACTIVE_STOP.lock().unwrap() = None;
    }
}

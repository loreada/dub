//! The clip commands and the recorder's own loop.
use crate::clip::{self, clip_dir, control_dir, videos_dir};
use crate::winlist;
use clap::Subcommand;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Subcommand)]
pub enum ClipCmd {
    /// Start the background clip daemon
    Start {
        /// Part of the window's title; without it, the window in front
        #[arg(short, long)]
        window: Option<String>,
        /// Internal: the handle of the window the panel chose, so there is no 3 s wait.
        #[arg(long, hide = true)]
        hwnd: Option<isize>,
        /// Seconds per segment, 60 at most
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=60))]
        segment: u64,
        /// Keep this many seconds of history, 120 at most
        #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..=120))]
        buffer: u64,
    },
    /// Stop the clip daemon
    Stop,
    /// Save the buffered clips to Videos\Dub
    Save {
        /// The file's name; without it, clip_<time>.mp4 in Videos\Dub
        #[arg(long)]
        name: Option<String>,
        /// Only the last this many seconds; without it, everything kept
        #[arg(long)]
        seconds: Option<u64>,
    },
    /// Internal: the daemon itself
    #[command(hide = true)]
    Daemon {
        #[arg(short, long)]
        window: Option<String>,
        /// Internal: the handle of the window chosen at start, so every piece stays on it.
        #[arg(long, hide = true)]
        hwnd: Option<isize>,
        #[arg(long, default_value_t = 10)]
        segment: u64,
        #[arg(long, default_value_t = 120)]
        buffer: u64,
    },
}

pub fn cmd_clip(action: ClipCmd) -> anyhow::Result<()> {
    match action {
        ClipCmd::Start {
            window,
            segment,
            buffer,
            hwnd,
        } => {
            if clip::running() {
                anyhow::bail!("the clip recorder is already running - `dub clip stop` ends it");
            }
            if let Err(e) = std::fs::create_dir_all(clip_dir()) {
                anyhow::bail!("could not create the clip folder {}: {}", clip_dir().display(), e);
            }
            let _ = std::fs::remove_file(control_dir().join(clip::STOP_REQUEST));
            let _ = std::fs::remove_file(control_dir().join(clip::SAVE_REQUEST));
            let _ = std::fs::remove_file(control_dir().join(clip::READY));

            // Choose the window. With -w the daemon looks for the title at every piece; without it,
            // take the window in front now (after a moment to switch to it) and hand its handle to
            // the daemon, so every piece stays on that one window.
            let (hwnd_arg, title) = match (&window, hwnd) {
                (Some(n), None) => {
                    let title = winlist::find_window(n)
                        .map(winlist::display_name)
                        .unwrap_or_else(|| n.clone());
                    (None, title)
                }
                // The panel already knows the exact window: its handle is used, no wait.
                _ => {
                    let (hw, title) = crate::resolve_hwnd(None, hwnd)?;
                    (Some(hw.0 as isize), title)
                }
            };

            let mut cmd = background_command(Stdio::null())?;
            cmd.arg("clip").arg("daemon");
            if let Some(w) = &window {
                cmd.arg("--window").arg(w);
            }
            if let Some(h) = hwnd_arg {
                cmd.arg("--hwnd").arg(h.to_string());
            }
            cmd.arg("--segment").arg(segment.to_string());
            cmd.arg("--buffer").arg(buffer.to_string());
            // Detach the inherited std handles so the daemon doesn't keep our pipes open.
            detach_std_handles();
            let child = cmd.spawn()?;
            let pid = child.id();
            // Wait for the recorder to say it is up, or to die (or hang) on the way.
            wait_for_start(&control_dir(), child, Duration::from_secs(5))?;
            println!(
                "clip daemon started (pid {}); window: {}; segments in {}",
                pid,
                title,
                clip_dir().display()
            );
            Ok(())
        }
        ClipCmd::Stop => {
            if !clip::running() {
                anyhow::bail!("the clip recorder is not running");
            }
            // Ask the daemon to finish politely; it deletes stop.request and clip.pid when done.
            std::fs::write(control_dir().join(clip::STOP_REQUEST), "")?;
            if clip::wait_until(Duration::from_secs(30), || !clip::running()) {
                println!("clip recorder stopped");
                Ok(())
            } else if clip::end_recorder() {
                // Stop means stop: one that hangs must not go on recording later.
                println!("the clip recorder gave no answer for 30 s, so it was ended");
                Ok(())
            } else {
                // A stopped-or-crashed recorder leaves its reason in the log.
                anyhow::bail!(
                    "no answer from the clip recorder after 30 s, and it could not be ended{}",
                    clip::log_hint(&control_dir())
                )
            }
        }
        ClipCmd::Save { name, seconds } => {
            if !clip::running() {
                anyhow::bail!("the clip recorder is not running");
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_secs();
            let base = name.unwrap_or_else(|| format!("clip_{}", now));
            let dest = videos_dir().join(format!("{}.mp4", base));
            let answer = clip::ask_to_save(&control_dir(), &dest, seconds, Duration::from_secs(30))?;
            println!("{}", answer);
            Ok(())
        }
        ClipCmd::Daemon {
            window,
            hwnd,
            segment,
            buffer,
        } => crate::clip_recorder::cmd_clip_daemon(window, hwnd, segment, buffer),
    }
}

/// Dub itself, to be started in the background: no console window, no input, no output but `stderr`.
pub(crate) fn background_command(stderr: Stdio) -> std::io::Result<Command> {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(stderr);
    cmd.creation_flags(windows::Win32::System::Threading::DETACHED_PROCESS.0);
    Ok(cmd)
}

/// Clear the inherit flag on the three std handles, right before spawning a detached
/// child. Without it the child inherits the parent's own std handles - a pipe the parent
/// was started with, say - and keeps them open after the parent has ended, so a program
/// reading the parent's output waits for the child to let go as well.
pub(crate) fn detach_std_handles() {
    use windows::Win32::Foundation::{HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation};
    use windows::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    unsafe {
        for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            if let Ok(handle) = GetStdHandle(id) {
                let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
            }
        }
    }
}

/// Wait for the recorder to report it is ready, or to die, or for `timeout` to pass.
/// Returns Ok once `ready` exists. Otherwise the recorder did not start: if it is still
/// running it was never ready, so stop the child this function was given and report why.
fn wait_for_start(
    control: &Path,
    mut child: std::process::Child,
    timeout: Duration,
) -> anyhow::Result<()> {
    let mut ready = false;
    let in_time = clip::wait_until(timeout, || {
        ready = clip::is_ready(control);
        // Anything but "still running" means that it died on the way.
        ready || !matches!(child.try_wait(), Ok(None))
    });
    if ready {
        return Ok(());
    }
    if !in_time {
        // Alive but never ready: hung in setup. Stop it so the next start is clean.
        let _ = child.kill();
        let _ = child.wait();
    }
    anyhow::bail!("the clip recorder did not start{}", clip::log_hint(control));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clip::tests::temp_folder;
    use clap::Parser;

    /// A child that lives about `seconds` and never writes a ready file.
    fn spawn_sleeper(seconds: u32) -> std::process::Child {
        std::process::Command::new("cmd")
            .args(["/C", &format!("ping -n {} 127.0.0.1 >nul", seconds + 1)])
            .spawn()
            .unwrap()
    }

    #[test]
    fn start_fails_when_the_recorder_never_reports_back() {
        let control = temp_folder("start-silent");
        let child = spawn_sleeper(2); // alive, never writes ready
        let err = wait_for_start(&control, child, Duration::from_millis(400))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("did not start"),
            "expected a 'did not start' error, got: {}",
            err
        );
    }

    #[test]
    fn start_succeeds_once_the_recorder_is_ready() {
        let control = temp_folder("start-ready");
        clip::mark_ready(&control).unwrap();
        let child = spawn_sleeper(1);
        wait_for_start(&control, child, Duration::from_millis(400)).unwrap();
    }

    #[test]
    fn start_fails_when_the_recorder_dies() {
        let control = temp_folder("start-dies");
        // Exits at once, never writes ready.
        let child = std::process::Command::new("cmd")
            .args(["/C", "exit"])
            .spawn()
            .unwrap();
        let err = wait_for_start(&control, child, Duration::from_secs(2))
            .unwrap_err()
            .to_string();
        assert!(err.contains("did not start"), "got: {}", err);
    }

    /// `clip start` hands the chosen window to the recorder: the handle as a hidden `--hwnd` when
    /// there was no `-w`, or the title as `--window` when there was.
    #[test]
    fn the_chosen_window_reaches_the_recorder() {
        #[derive(clap::Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: ClipCmd,
        }

        // Without -w: the handle goes over, and the title is absent.
        match TestCli::parse_from(["dub", "daemon", "--hwnd", "123456"]).cmd {
            ClipCmd::Daemon {
                window, hwnd, ..
            } => {
                assert_eq!(hwnd, Some(123456));
                assert_eq!(window, None);
            }
            _ => panic!("`clip daemon --hwnd` must parse as Daemon"),
        }
        // With -w: the title goes over, and the handle is absent.
        match TestCli::parse_from(["dub", "daemon", "--window", "Game"]).cmd {
            ClipCmd::Daemon {
                window, hwnd, ..
            } => {
                assert_eq!(window.as_deref(), Some("Game"));
                assert_eq!(hwnd, None);
            }
            _ => panic!("`clip daemon --window` must parse as Daemon"),
        }
    }

    /// `clip start` also takes the panel's handle as a hidden `--hwnd`, so the daemon is started
    /// on the exact window without the 3 s wait.
    #[test]
    fn the_start_takes_an_explicit_hwnd() {
        #[derive(clap::Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: ClipCmd,
        }

        match TestCli::parse_from(["dub", "start", "--hwnd", "654321"]).cmd {
            ClipCmd::Start {
                window, hwnd, ..
            } => {
                assert_eq!(hwnd, Some(654321));
                assert_eq!(window, None);
            }
            _ => panic!("`clip start --hwnd` must parse as Start"),
        }
        match TestCli::parse_from(["dub", "start"]).cmd {
            ClipCmd::Start { hwnd, .. } => assert_eq!(hwnd, None),
            _ => panic!("`clip start` must parse as Start"),
        }
    }

    /// A `dub`-like child that has already ended.
    fn ended_child() -> std::process::Child {
        let mut child = std::process::Command::new("cmd").args(["/C", "exit"]).spawn().unwrap();
        child.wait().unwrap();
        child
    }

    /// The message names clip.log when there is one, and only then.
    #[test]
    fn a_failed_start_points_at_the_log_only_if_there_is_one() {
        let control = temp_folder("start-hint");
        let start = || {
            wait_for_start(&control, ended_child(), Duration::from_secs(10)).unwrap_err().to_string()
        };
        assert_eq!(start(), "the clip recorder did not start");
        let log = control.join("clip.log");
        std::fs::write(&log, "a line\n").unwrap();
        assert_eq!(start(), format!("the clip recorder did not start - see {}", log.display()));
        let _ = std::fs::remove_dir_all(&control);
    }

    /// The `ready` file is looked at before the child: a recorder that got ready counts as started,
    /// even if it has ended by then.
    #[test]
    fn a_recorder_that_got_ready_counts_as_started_even_if_it_has_ended() {
        let control = temp_folder("start-ready-ended");
        clip::mark_ready(&control).unwrap();
        wait_for_start(&control, ended_child(), Duration::from_secs(10)).unwrap();
        let _ = std::fs::remove_dir_all(&control);
    }
}

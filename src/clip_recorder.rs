//! The clip recorder's own loop: one piece after another, each a `Recorder::run`.
//! Split out of `clip_daemon.rs`, which keeps the `clip` commands and `wait_for_start`.
//!
//! Pieces overlap: a piece is stopped only once the next one's first picture has reached its file,
//! so the old one records a little past its length and no moment is lost between them. The loop
//! keeps at most two recorders alive and closes the old one completely before the piece after it
//! starts, so graphics memory does not grow.
use crate::clip::{self, clip_dir, control_dir, pid_path};
use crate::record::{self, PieceReport};
use crate::winlist;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};
use std::sync::{Arc,atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Foundation::HWND;

/// A piece with no first picture after this long counts as "can't start".
const FIRST_PIC_TIMEOUT: Duration = Duration::from_secs(3);
/// How long to wait before trying to start a piece again after one could not start.
const RETRY_AFTER: Duration = Duration::from_secs(2);
/// How long to wait while the window is minimised. Checking `IsIconic` costs nothing, so this is
/// short and recording resumes quickly once the window is back.
const MINIMIZED_RETRY: Duration = Duration::from_millis(200);
/// How long the old piece goes on after the next one reports its first picture. The join blends the
/// two pieces' sound, and that needs sound from both around the change, so the old one is not
/// stopped the moment the next begins.
const OVERLAP_TAIL: Duration = Duration::from_millis(200);

/// A running clip piece: the loop can stop it and learns how it ended.
struct Piece {
    /// Set to end the piece; the recorder winds down and its file is closed.
    stop: Arc<AtomicBool>,
    /// The piece reports `Recording` when its first picture reaches the file, then `Ended`.
    report_rx: Receiver<PieceReport>,
    /// The piece's file, so a failed or picture-less piece can be deleted.
    seg_path: PathBuf,
    /// When the piece started, so the loop knows when to bring on the next one.
    started: Instant,
    /// The time of the piece's first picture, once it has reported it. The file is renamed to this
    /// when the piece is finished, so the join can order and place pieces by it.
    first_pic: Option<SystemTime>,
}

/// Start one piece in a thread of its own. `Recorder` holds COM objects, so it is made, used and
/// dropped in that one thread, with `com_init_mt()` at its start. The thread reports `Recording`
/// (via the writer, once the first picture reaches the file) and `Ended` (when `run()` returns).
/// Nothing here ends the piece on a timer: the loop stops it once the next one is recording. On
/// `Err` the reason goes to clip.log and the piece's file is the caller's to delete.
fn start_piece(hwnd: HWND, seg_path: PathBuf) -> Result<Piece, String> {
    // What the thread sends once `Recorder::new` has run: the stop handle, or why it failed.
    let (start_tx, start_rx) = sync_channel::<Result<Arc<AtomicBool>, String>>(0);
    let (report_tx, report_rx) = sync_channel::<PieceReport>(4);
    let path_for_thread = seg_path.clone();
    let started = Instant::now();
    // HWND is a raw handle (!Send), so it travels to the piece thread wrapped.
    let hwnd_wrap = record::SendWrap(hwnd);

    std::thread::spawn(move || {
        record::com_init_mt();
        let hwnd = hwnd_wrap.into_inner();
        let mut recorder = match record::Recorder::new(hwnd, path_for_thread.to_str().unwrap(), true, 30)
        {
            Ok(r) => r,
            Err(e) => {
                // The reason goes back to the loop for clip.log.
                let _ = start_tx.send(Err(e.to_string()));
                return;
            }
        };
        let stop = recorder.stop_handle();
        if start_tx.send(Ok(stop)).is_err() {
            return; // The caller gave up after 10 s: nobody could stop this recording.
        }

        // The writer reports `Recording` on report_tx once the first picture reaches the file. The
        // loop stops the piece when the next one is recording; nothing here ends it on its own.
        let run_err = recorder.run(Some(report_tx.clone()));
        // Dropping the recorder closes the file and writes the piece's ending.
        drop(recorder);
        let _ = report_tx.send(PieceReport::Ended(run_err));
    });

    match start_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(stop)) => Ok(Piece {
            stop,
            report_rx,
            seg_path,
            started,
            first_pic: None,
        }),
        Ok(Err(reason)) => Err(reason),
        Err(_) => Err("the piece did not report that it started within 10 s".to_string()),
    }
}

/// Wait until the piece reaches its length, ends on its own, or a save/stop request arrives. Returns
/// the piece's `Ended` result if it ended while waiting, so the loop does not have to wait for it
/// again in `finish_piece`.
fn wait_piece(control: &Path, piece: &mut Piece, segment: Duration) -> Option<record::PieceResult> {
    loop {
        if clip::requested(control) {
            return None;
        }
        match piece.report_rx.try_recv() {
            Ok(PieceReport::Ended(r)) => return Some(r),
            Ok(PieceReport::Recording(t)) => piece.first_pic = Some(t),
            // The piece thread is gone without sending `Ended`: it ended, we just have no result.
            Err(TryRecvError::Disconnected) => return Some(Ok(Vec::new())),
            Err(TryRecvError::Empty) => {}
        }
        if piece.started.elapsed() >= segment {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Record how a piece ended in clip.log, keep its file, and prune the buffer. `ended` is the
/// piece's `Ended` result if the loop already saw it; otherwise the piece is stopped first (with
/// `stop_now`) and waited for here. An unfinished file on a failed piece is deleted.
fn finish_piece(
    mut piece: Piece,
    stop_now: bool,
    ended: Option<record::PieceResult>,
    errlog: &mut clip::ErrLog,
    wname: &str,
    dir: &Path,
    buffer: u64,
) -> bool {
    if stop_now {
        piece.stop.store(true, Ordering::Relaxed);
    }
    // With no result yet, the piece is still running (or just ended): wait for its `Ended`.
    let result = ended.unwrap_or_else(|| loop {
        match piece.report_rx.recv() {
            // A first picture nobody read yet still names the piece: this happens when a save
            // arrives before `wait_piece` could read the report.
            Ok(PieceReport::Recording(t)) => piece.first_pic = Some(t),
            Ok(PieceReport::Ended(r)) => break r,
            // The piece thread is gone without sending `Ended`: it ended, we just have no result.
            Err(_) => break Ok(Vec::new()),
        }
    });
    let mut errored = false;
    match result {
        Ok(gaps) => {
            // A sound gap is not a failure: the piece is kept, and clip.log gets one line.
            if gaps.is_empty() {
                errlog.success();
            } else {
                errlog.error(&format!("window \"{}\": {}", wname, record::format_gaps(&gaps)));
            }
        }
        Err(e) => {
            errored = true;
            errlog.error(&format!("recording failed for window \"{}\": {}", wname, e));
            // A finished piece keeps everything written before the failure; only an unfinished
            // one is thrown away. The error is logged either way.
            if !clip::is_finished(&piece.seg_path) {
                let _ = std::fs::remove_file(&piece.seg_path);
            }
        }
    }
    // A kept piece is renamed to its first picture's time, so the join can order and place it by the
    // name. A piece with no first picture, or one whose file was thrown away, keeps its name.
    if let Some(t) = piece.first_pic {
        let renamed = clip::piece_path(dir, t);
        if renamed != piece.seg_path && piece.seg_path.exists() {
            let _ = std::fs::rename(&piece.seg_path, &renamed);
        }
    }
    clip::prune(dir, buffer);
    errored
}

/// What the window looks like right now, for the loop to decide whether to start a piece.
enum WindowNow {
    /// Record this window.
    Record(HWND),
    /// The window is minimised: it gives no picture, so no new piece starts until it is back.
    Minimized,
    /// The chosen window is gone for good.
    Closed,
    /// With `-w`, no window has the title right now.
    Missing,
}

/// Write to clip.log why the recorder cannot run, and give the same text back as the error.
fn fail(errlog: &mut clip::ErrLog, why: String) -> anyhow::Error {
    errlog.error(&why);
    anyhow::Error::msg(why)
}

pub fn cmd_clip_daemon(
    window: Option<String>,
    hwnd: Option<isize>,
    segment: u64,
    buffer: u64,
) -> anyhow::Result<()> {
    let dir = clip_dir();
    let control = control_dir();
    // The log is ready before anything can fail, so even the folder-creation error below is heard.
    let mut errlog = clip::ErrLog::new(&control);

    // Without -w, `clip start` chose the window and hands its handle here. The process id it had at
    // the start is kept, so a handle later reused by another process reads as "closed".
    let fixed = hwnd.map(|h| {
        let h = HWND(h as *mut _);
        (h, winlist::window_pid(h))
    });
    // The recorder must not choose a window by itself. Without --window or a hidden --hwnd from
    // `clip start` there is nothing to record, so say so in clip.log and end, rather than taking
    // whatever window happens to be in front.
    let Some(wname) = window.or_else(|| fixed.map(|(h, _)| winlist::display_name(h))) else {
        let msg = "clip daemon started with no window: pass --window, or let `clip start` choose one";
        return Err(fail(&mut errlog, msg.to_string()));
    };

    // No COM init here: main() already put this thread in STA, and each piece thread initialises MT
    // on its own. Asking for MT again on the main thread only earns RPC_E_CHANGED_MODE.

    if let Err(e) = std::fs::create_dir_all(&dir) {
        return Err(fail(&mut errlog, format!("could not create the clip folder {}: {}", dir.display(), e)));
    }
    // Held until this process ends: there is only ever one recorder, and the files below are its own.
    let held = match clip::hold_pid(&pid_path()) {
        Ok(file) => file,
        Err(e) => return Err(fail(&mut errlog, format!("could not hold {}: {}", pid_path().display(), e))),
    };
    // A recorder that crashed leaves its pieces behind.
    clip::clear(&dir);
    record::SILENT.store(clip::sound_off(&control), Ordering::Relaxed);
    // The switch works at once, whatever the loop below is waiting for.
    let switch = control.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(20));
        record::SILENT.store(clip::sound_off(&switch), Ordering::Relaxed);
    });
    // The recorder is up and waiting, even if the window is not open yet. If the ready file
    // cannot be written, `clip start` would wait five seconds and find only "did not start";
    // name the real reason here and end at once instead of looping to be stopped.
    if let Err(e) = clip::mark_ready(&control) {
        let ready = control.join(clip::READY);
        return Err(fail(&mut errlog, format!("could not write the ready file {}: {}", ready.display(), e)));
    }

    let segment = Duration::from_secs(segment);
    // Set once the chosen window is gone, so later pieces wait instead of recording another window.
    let mut closed = false;
    // With `-w`: the window that was found, its process and its program. It is kept until it closes or
    // its title changes, and only a window of the same program can follow it: a web page can have any
    // title.
    let mut found: Option<(HWND, u32, Option<String>)> = None;
    // What the window looks like now. The chosen window, once closed, stays closed.
    let resolve = || -> WindowNow {
        let hwnd = if let Some((h, start_pid)) = fixed {
            closed = closed || winlist::window_closed(h, start_pid);
            if closed {
                return WindowNow::Closed;
            }
            h
        } else {
            // Without a handle, the name is the title given with `-w`.
            let named = |h: HWND| winlist::display_name(h).to_lowercase().contains(&wname.to_lowercase());
            match &found {
                Some((h, pid, _)) if !winlist::window_closed(*h, *pid) && named(*h) => *h,
                // Its program could not be read, so nothing can follow it.
                Some((_, _, None)) => return WindowNow::Missing,
                _ => {
                    let program = found.as_ref().and_then(|(_, _, program)| program.clone());
                    let Some(h) = winlist::find_window_of(&wname, program.as_deref()) else {
                        return WindowNow::Missing;
                    };
                    let pid = winlist::window_pid(h);
                    found = Some((h, pid, program.or_else(|| winlist::process_path(pid))));
                    h
                }
            }
        };
        if winlist::is_minimized(hwnd) { WindowNow::Minimized } else { WindowNow::Record(hwnd) }
    };

    run_clip_loop(&control, &dir, buffer, segment, &wname, &mut errlog, resolve, start_piece);

    // Nothing can be saved any more, so nothing stays on the disk.
    clip::clear(&dir);
    // Keep the order: stop.request, then clip.pid, then done.
    let _ = std::fs::remove_file(control.join(clip::STOP_REQUEST));
    drop(held);
    let _ = std::fs::remove_file(pid_path());
    Ok(())
}

/// The clip loop: keep a piece recording, stopping it only once the next one's first picture has
/// reached its file, so the old one records a little past its length and no moment is lost between
/// them. `resolve` says what the window looks like now; `start` makes a piece for a window. Both are
/// passed in so a test can drive the loop with no window and fake pieces.
fn run_clip_loop(
    control: &Path,
    dir: &Path,
    buffer: u64,
    segment: Duration,
    wname: &str,
    errlog: &mut clip::ErrLog,
    mut resolve: impl FnMut() -> WindowNow,
    mut start: impl FnMut(HWND, PathBuf) -> Result<Piece, String>,
) {
    // When this recorder began. A save holds only pieces from it, so pieces of an earlier run (a
    // different window) are left out even though they are still young files.
    let started = SystemTime::now();
    // The piece currently recording, if any. The next one is started while this is still going.
    let mut current: Option<Piece> = None;
    let mut logged_closed = false;
    // Start a piece now. If the recorder cannot be made, delete any file it left, say `what` failed
    // and why, and wait a moment, so the loop can try again.
    let mut try_start = |errlog: &mut clip::ErrLog, hwnd: HWND, what: &str| {
        let seg_path = clip::piece_path(dir, SystemTime::now());
        match start(hwnd, seg_path.clone()) {
            Ok(piece) => Some(piece),
            Err(reason) => {
                let _ = std::fs::remove_file(&seg_path);
                errlog.error(&format!("{} for window \"{}\": {}", what, wname, reason));
                clip::wait_until(RETRY_AFTER, || clip::requested(control));
                None
            }
        }
    };

    while !clip::stop_requested(control) {
        clip::answer_save(control, dir, buffer, started);
        let pause = match resolve() {
            WindowNow::Record(hwnd) => {
                // Make sure a piece is recording.
                if current.is_none() {
                    current = try_start(errlog, hwnd, "recorder failed to start");
                    continue;
                }
                None
            }
            WindowNow::Closed => {
                if !logged_closed {
                    logged_closed = true;
                    errlog.error(&format!("the window \"{}\" closed", wname));
                }
                Some(RETRY_AFTER)
            }
            WindowNow::Missing => {
                errlog.error(&format!("no window matches \"{}\"", wname));
                Some(RETRY_AFTER)
            }
            // A minimised window gives no picture: recording goes on as soon as the window is back.
            WindowNow::Minimized => Some(MINIMIZED_RETRY),
        };
        if let Some(pause) = pause {
            // No new piece starts. Let the current one reach its length (or end on its own), then stop
            // it. A closed window usually ends the recorder itself, so this is usually quick.
            if let Some(mut p) = current.take() {
                let ended = wait_piece(control, &mut p, segment);
                finish_piece(p, true, ended, errlog, wname, dir, buffer);
            }
            clip::wait_until(pause, || clip::requested(control));
            continue;
        }

        let cur = current.as_mut().unwrap();
        // Wait until the piece reaches its length, ends on its own, or a save/stop arrives.
        let ended = wait_piece(control, cur, segment);

        // No next piece after `clip stop`, or when this one ended on its own (window closed, encoder
        // error). Otherwise ask again: the window may have changed while the piece ran - minimised,
        // closed, or a different window now has the title - and a new piece must never start from an
        // old answer.
        let stopping = clip::stop_requested(control);
        let next_window = if stopping || ended.is_some() { None } else { Some(resolve()) };
        let Some(WindowNow::Record(hwnd)) = next_window else {
            // Finish the running piece and keep what was written.
            let p = current.take().unwrap();
            let errored = finish_piece(p, true, ended, errlog, wname, dir, buffer);
            if stopping {
                break;
            }
            if errored {
                clip::wait_until(RETRY_AFTER, || clip::requested(control));
            }
            // Let the loop top ask again and wait as the new state needs.
            continue;
        };

        // The piece reached its length (or a save arrived): change pieces. Start the next,
        // wait for its first picture, then stop the old one, so the two overlap only by as
        // long as the start takes and no moment is lost.
        let Some(mut next) = try_start(errlog, hwnd, "the next piece could not start") else {
            continue; // The old one goes on.
        };

        // Wait for the next piece's first picture. Without it the piece counts as unable to
        // start: stop it, delete its file, and let the old one carry on.
        let Ok(PieceReport::Recording(t)) = next.report_rx.recv_timeout(FIRST_PIC_TIMEOUT) else {
            next.stop.store(true, Ordering::Relaxed);
            // Wait for the piece to really end so its file is closed before it is deleted: the
            // one report that arrives may be a late `Recording`, not `Ended`, and on Windows a
            // file that is still open cannot be removed.
            while let Ok(PieceReport::Recording(_)) = next.report_rx.recv() {}
            let _ = std::fs::remove_file(&next.seg_path);
            errlog.error(&format!(
                "the next piece had no first picture for window \"{}\"",
                wname
            ));
            clip::wait_until(RETRY_AFTER, || clip::requested(control));
            continue;
        };
        next.first_pic = Some(t);

        // The next piece is recording. Let the old one go on for a short tail so the join has
        // sound from both pieces to blend, then stop it and wait for its end, so the old one
        // is closed completely before the piece after it starts.
        let old = current.take().unwrap();
        std::thread::sleep(OVERLAP_TAIL);
        let errored = finish_piece(old, true, None, errlog, wname, dir, buffer);
        current = Some(next);
        if errored {
            clip::wait_until(RETRY_AFTER, || clip::requested(control));
        }
    }

    // A piece still running when the loop ends is finished, so no new one starts and the file closes.
    if let Some(p) = current.take() {
        finish_piece(p, true, None, errlog, wname, dir, buffer);
    }
    // A save that arrived while the loop was ending still gets answered.
    clip::answer_save(control, dir, buffer, started);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clip::tests::temp_folder;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    /// A piece that reports `Recording` after `pic_delay`, then runs until the loop stops it (the
    /// real recorder has no timer of its own), then reports `Ended` and logs when it started and
    /// ended. Always starts successfully.
    fn fake_pieces(
        pic_delay: Duration,
        log: Arc<Mutex<Vec<(Instant, Instant)>>>,
    ) -> impl FnMut(HWND, PathBuf) -> Result<Piece, String> {
        move |_hwnd: HWND, seg_path: PathBuf| {
            let (report_tx, report_rx) = sync_channel::<PieceReport>(4);
            let stop = Arc::new(AtomicBool::new(false));
            let stop_w = stop.clone();
            let log_w = log.clone();
            let started = Instant::now();
            std::thread::spawn(move || {
                std::thread::sleep(pic_delay);
                let _ = report_tx.send(PieceReport::Recording(SystemTime::now()));
                while !stop_w.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = report_tx.send(PieceReport::Ended(Ok(Vec::new())));
                log_w.lock().unwrap().push((started, Instant::now()));
            });
            Ok(Piece { stop, report_rx, seg_path, started, first_pic: None })
        }
    }

    /// A piece is stopped only once the next one's first picture has reached its file,
    /// so consecutive pieces share a moment and no hole is left between them.
    #[test]
    fn pieces_overlap_so_no_moment_is_lost() {
        let control = temp_folder("loop-overlap");
        let dir = control.join("clips");
        std::fs::create_dir_all(&dir).unwrap();
        let mut errlog = clip::ErrLog::new(&control);
        let segment = Duration::from_millis(1000);
        let pic_delay = Duration::from_millis(100);
        let log: Arc<Mutex<Vec<(Instant, Instant)>>> = Arc::new(Mutex::new(Vec::new()));
        let mut start = fake_pieces(pic_delay, log.clone());
        let mut resolve = || WindowNow::Record(HWND(std::ptr::null_mut()));

        let control_thread = control.clone();
        let dir_thread = dir.clone();
        let handle = std::thread::spawn(move || {
            run_clip_loop(&control_thread, &dir_thread, 120, segment, "test", &mut errlog, &mut resolve, &mut start);
        });
        clip::wait_until(Duration::from_secs(10), || log.lock().unwrap().len() >= 3);
        std::fs::write(control.join(clip::STOP_REQUEST), "stop").unwrap();
        handle.join().unwrap();

        let log = log.lock().unwrap();
        assert!(log.len() >= 3, "expected at least 3 pieces, got {}", log.len());
        for w in log.windows(2) {
            let (_old_start, old_end) = w[0];
            let (next_start, _next_end) = w[1];
            // The next piece starts before the old one stops, so no moment is lost between them.
            assert!(
                next_start <= old_end,
                "a hole between pieces: old ends {:?}, next starts {:?}",
                old_end,
                next_start
            );
            // And they share only the time to the next picture plus the old piece's short tail, not
            // a whole piece.
            let overlap = old_end.duration_since(next_start);
            // The old piece goes on for its tail after the next one's first picture, so the join has
            // sound from both to blend.
            assert!(
                overlap >= OVERLAP_TAIL,
                "the old piece did not go on for its tail: {:?}",
                overlap
            );
            assert!(
                overlap <= pic_delay + OVERLAP_TAIL + Duration::from_millis(200),
                "pieces overlap too much: {:?}",
                overlap
            );
        }
    }

    /// `clip stop`: the running piece is finished and no new one starts.
    #[test]
    fn clip_stop_finishes_the_running_piece_and_starts_no_new_one() {
        let control = temp_folder("loop-stop");
        let dir = control.join("clips");
        std::fs::create_dir_all(&dir).unwrap();
        let mut errlog = clip::ErrLog::new(&control);
        // Long enough that the piece would not reach its length before the stop arrives.
        let segment = Duration::from_millis(5000);
        let log: Arc<Mutex<Vec<(Instant, Instant)>>> = Arc::new(Mutex::new(Vec::new()));
        let mut start = fake_pieces(Duration::from_millis(10), log.clone());
        let mut resolve = || WindowNow::Record(HWND(std::ptr::null_mut()));

        let control_thread = control.clone();
        let dir_thread = dir.clone();
        let handle = std::thread::spawn(move || {
            run_clip_loop(&control_thread, &dir_thread, 120, segment, "test", &mut errlog, &mut resolve, &mut start);
        });
        std::thread::sleep(Duration::from_millis(300));
        std::fs::write(control.join(clip::STOP_REQUEST), "stop").unwrap();
        handle.join().unwrap();
        std::thread::sleep(Duration::from_millis(300));

        let n = log.lock().unwrap().len();
        assert!(n >= 1, "the running piece should have been finished");
        assert_eq!(n, 1, "no new piece should start after a stop, got {} pieces", n);
    }

    /// The next piece can't start: the old one goes on, and it is the only piece recorded.
    #[test]
    fn a_piece_that_cannot_start_leaves_the_old_one_going() {
        let control = temp_folder("loop-cant-start");
        let dir = control.join("clips");
        std::fs::create_dir_all(&dir).unwrap();
        let mut errlog = clip::ErrLog::new(&control);
        let segment = Duration::from_millis(800);
        let log: Arc<Mutex<Vec<(Instant, Instant)>>> = Arc::new(Mutex::new(Vec::new()));
        let log_w = log.clone();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_w = attempts.clone();
        let mut start = move |_hwnd: HWND, seg_path: PathBuf| -> Result<Piece, String> {
            if attempts_w.fetch_add(1, Ordering::SeqCst) > 0 {
                // Only the first piece can start; every later try fails.
                return Err("the recorder could not be made".to_string());
            }
            let (report_tx, report_rx) = sync_channel::<PieceReport>(4);
            let stop = Arc::new(AtomicBool::new(false));
            let stop_w = stop.clone();
            let log2 = log_w.clone();
            let started = Instant::now();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(10));
                let _ = report_tx.send(PieceReport::Recording(SystemTime::now()));
                while !stop_w.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = report_tx.send(PieceReport::Ended(Ok(Vec::new())));
                log2.lock().unwrap().push((started, Instant::now()));
            });
            Ok(Piece { stop, report_rx, seg_path, started, first_pic: None })
        };
        let mut resolve = || WindowNow::Record(HWND(std::ptr::null_mut()));

        let control_thread = control.clone();
        let dir_thread = dir.clone();
        let handle = std::thread::spawn(move || {
            run_clip_loop(&control_thread, &dir_thread, 120, segment, "test", &mut errlog, &mut resolve, &mut start);
        });
        // The first piece runs, then every attempt to start the next fails. Give it time to finish
        // the first piece and retry a couple of times, then stop.
        std::thread::sleep(Duration::from_millis(3500));
        std::fs::write(control.join(clip::STOP_REQUEST), "stop").unwrap();
        handle.join().unwrap();

        let n = log.lock().unwrap().len();
        assert_eq!(n, 1, "only the first piece should have been recorded, got {}", n);
    }

    /// A piece with no first picture is dropped and its file deleted; the old one goes on.
    #[test]
    fn a_piece_with_no_first_picture_is_dropped_and_the_old_one_goes_on() {
        let control = temp_folder("loop-no-pic");
        let dir = control.join("clips");
        std::fs::create_dir_all(&dir).unwrap();
        let mut errlog = clip::ErrLog::new(&control);
        let segment = Duration::from_millis(800);
        let log: Arc<Mutex<Vec<(Instant, Instant)>>> = Arc::new(Mutex::new(Vec::new()));
        let log_w = log.clone();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_w = attempts.clone();
        let mut start = move |_hwnd: HWND, seg_path: PathBuf| -> Result<Piece, String> {
            let n = attempts_w.fetch_add(1, Ordering::SeqCst);
            let (report_tx, report_rx) = sync_channel::<PieceReport>(4);
            let stop = Arc::new(AtomicBool::new(false));
            let stop_w = stop.clone();
            let log2 = log_w.clone();
            let started = Instant::now();
            std::thread::spawn(move || {
                if n == 0 {
                    // Only the first piece ever reports its first picture.
                    std::thread::sleep(Duration::from_millis(10));
                    let _ = report_tx.send(PieceReport::Recording(SystemTime::now()));
                }
                // Later pieces run but never report a first picture, so the loop drops them.
                while !stop_w.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = report_tx.send(PieceReport::Ended(Ok(Vec::new())));
                if n == 0 {
                    log2.lock().unwrap().push((started, Instant::now()));
                }
            });
            Ok(Piece { stop, report_rx, seg_path, started, first_pic: None })
        };
        let mut resolve = || WindowNow::Record(HWND(std::ptr::null_mut()));

        let control_thread = control.clone();
        let dir_thread = dir.clone();
        let handle = std::thread::spawn(move || {
            run_clip_loop(&control_thread, &dir_thread, 120, segment, "test", &mut errlog, &mut resolve, &mut start);
        });
        // The first piece records; the next starts but never reports, so it is dropped after the
        // 3 s first-picture timeout and the old one goes on. Then stop.
        std::thread::sleep(Duration::from_millis(4500));
        std::fs::write(control.join(clip::STOP_REQUEST), "stop").unwrap();
        handle.join().unwrap();

        let n = log.lock().unwrap().len();
        assert_eq!(n, 1, "only the first piece should have been recorded, got {}", n);
    }

    /// A minimised window starts no new piece: the current one ends at its length and recording
    /// stays paused until the window is back.
    #[test]
    fn a_minimised_window_starts_no_new_piece() {
        let control = temp_folder("loop-minimized");
        let dir = control.join("clips");
        std::fs::create_dir_all(&dir).unwrap();
        let mut errlog = clip::ErrLog::new(&control);
        let segment = Duration::from_millis(600);
        let log: Arc<Mutex<Vec<(Instant, Instant)>>> = Arc::new(Mutex::new(Vec::new()));
        let mut start = fake_pieces(Duration::from_millis(10), log.clone());
        // Record once to start a piece, then stay minimised.
        let flips = Arc::new(AtomicUsize::new(0));
        let flips_w = flips.clone();
        let mut resolve = move || {
            if flips_w.fetch_add(1, Ordering::SeqCst) == 0 {
                WindowNow::Record(HWND(std::ptr::null_mut()))
            } else {
                WindowNow::Minimized
            }
        };

        let control_thread = control.clone();
        let dir_thread = dir.clone();
        let handle = std::thread::spawn(move || {
            run_clip_loop(&control_thread, &dir_thread, 120, segment, "test", &mut errlog, &mut resolve, &mut start);
        });
        // The first piece ends at its length while the window is minimised; no new piece starts.
        std::thread::sleep(Duration::from_millis(2800));
        std::fs::write(control.join(clip::STOP_REQUEST), "stop").unwrap();
        handle.join().unwrap();

        let n = log.lock().unwrap().len();
        assert_eq!(n, 1, "only the first piece should be recorded, got {}", n);
    }

    /// The window can be minimised while a piece is running. The loop must ask again before starting
    /// a new piece, so it never starts one from an old answer: `start` is called exactly once.
    #[test]
    fn a_piece_never_starts_from_an_old_window_answer() {
        let control = temp_folder("loop-stale-resolve");
        let dir = control.join("clips");
        std::fs::create_dir_all(&dir).unwrap();
        let mut errlog = clip::ErrLog::new(&control);
        let segment = Duration::from_millis(600);
        let log: Arc<Mutex<Vec<(Instant, Instant)>>> = Arc::new(Mutex::new(Vec::new()));

        // Counts how often a piece is started, and otherwise behaves like `fake_pieces`.
        let starts = Arc::new(AtomicUsize::new(0));
        let starts_w = starts.clone();
        let log_w = log.clone();
        let pic_delay = Duration::from_millis(10);
        let mut start = move |_hwnd: HWND, seg_path: PathBuf| -> Result<Piece, String> {
            starts_w.fetch_add(1, Ordering::SeqCst);
            let (report_tx, report_rx) = sync_channel::<PieceReport>(4);
            let stop = Arc::new(AtomicBool::new(false));
            let stop_w = stop.clone();
            let log2 = log_w.clone();
            let started = Instant::now();
            std::thread::spawn(move || {
                std::thread::sleep(pic_delay);
                let _ = report_tx.send(PieceReport::Recording(SystemTime::now()));
                while !stop_w.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = report_tx.send(PieceReport::Ended(Ok(Vec::new())));
                log2.lock().unwrap().push((started, Instant::now()));
            });
            Ok(Piece { stop, report_rx, seg_path, started, first_pic: None })
        };

        // Record for the first two looks - the loop starts a piece, then waits for it to reach its
        // length - and minimised after that, including the re-check before the next piece would
        // start. Without the re-check the loop would start a second piece from the old answer.
        let flips = Arc::new(AtomicUsize::new(0));
        let flips_w = flips.clone();
        let mut resolve = move || {
            if flips_w.fetch_add(1, Ordering::SeqCst) < 2 {
                WindowNow::Record(HWND(std::ptr::null_mut()))
            } else {
                WindowNow::Minimized
            }
        };

        let control_thread = control.clone();
        let dir_thread = dir.clone();
        let handle = std::thread::spawn(move || {
            run_clip_loop(&control_thread, &dir_thread, 120, segment, "test", &mut errlog, &mut resolve, &mut start);
        });
        std::thread::sleep(Duration::from_millis(2800));
        std::fs::write(control.join(clip::STOP_REQUEST), "stop").unwrap();
        handle.join().unwrap();

        let n = starts.load(Ordering::SeqCst);
        assert_eq!(n, 1, "start should be called exactly once, got {}", n);
        assert_eq!(log.lock().unwrap().len(), 1, "the one piece should be recorded");
    }

    /// A finished piece is renamed to its first picture's time, not the time the recorder was built,
    /// so the join can order and place pieces by the name.
    #[test]
    fn a_finished_piece_is_named_after_its_first_picture() {
        let control = temp_folder("loop-rename");
        let dir = control.join("clips");
        std::fs::create_dir_all(&dir).unwrap();
        let mut errlog = clip::ErrLog::new(&control);

        // The piece's file is named after the moment it started; the first picture is 500 ms later.
        let start = SystemTime::now();
        let seg_path = clip::piece_path(&dir, start);
        std::fs::write(&seg_path, b"piece").unwrap();
        let pic_time = start + Duration::from_millis(500);

        let (report_tx, report_rx) = sync_channel::<PieceReport>(4);
        drop(report_tx);
        let piece = Piece {
            stop: Arc::new(AtomicBool::new(false)),
            report_rx,
            seg_path: seg_path.clone(),
            started: Instant::now(),
            first_pic: Some(pic_time),
        };
        // `ended` is already known, so finish_piece keeps the piece without waiting.
        finish_piece(piece, false, Some(Ok(Vec::new())), &mut errlog, "test", &dir, 120);

        let renamed = clip::piece_path(&dir, pic_time);
        assert!(renamed.exists(), "the piece was not renamed to its first picture's time");
        assert!(!seg_path.exists(), "the old name should be gone");
        assert_eq!(std::fs::read(&renamed).unwrap(), b"piece");
    }

    /// A piece whose first picture was reported but never read - a save arrived before `wait_piece`
    /// could read it - must still be named after that picture, not left with its early name.
    #[test]
    fn a_piece_whose_first_picture_was_not_read_yet_is_named_after_it() {
        let control = temp_folder("loop-late-report");
        let dir = control.join("clips");
        std::fs::create_dir_all(&dir).unwrap();
        let mut errlog = clip::ErrLog::new(&control);

        let start = SystemTime::now();
        let seg_path = clip::piece_path(&dir, start);
        std::fs::write(&seg_path, b"piece").unwrap();
        let pic_time = start + Duration::from_millis(500);

        // The channel holds `Recording` then `Ended`, unread - as it would be if a save arrived
        // before `wait_piece` could read the report.
        let (report_tx, report_rx) = sync_channel::<PieceReport>(4);
        report_tx.send(PieceReport::Recording(pic_time)).unwrap();
        report_tx.send(PieceReport::Ended(Ok(Vec::new()))).unwrap();
        drop(report_tx);

        let piece = Piece {
            stop: Arc::new(AtomicBool::new(false)),
            report_rx,
            seg_path: seg_path.clone(),
            started: Instant::now(),
            first_pic: None,
        };
        // `ended` is None, so finish_piece must wait for the reports and read the picture's time.
        finish_piece(piece, false, None, &mut errlog, "test", &dir, 120);

        let renamed = clip::piece_path(&dir, pic_time);
        assert!(renamed.exists(), "the piece kept its early name: {:?}", seg_path);
        assert!(!seg_path.exists(), "the old name should be gone");
    }

    // --- how the running loop ends, drops and saves pieces ---

    /// The smallest file `clip::is_finished` takes for a whole video: an empty `moov` box.
    const FINISHED: &[u8] = b"\0\0\0\x08moov";

    /// What the fake pieces of one test did, in order.
    #[derive(Default)]
    struct Seen {
        starts: Vec<Instant>,
        pics: Vec<SystemTime>,
        ends: Vec<Instant>,
    }

    /// A piece with a real file: unfinished while it records, as a video is. It reports its first
    /// picture after 20 ms and ends when the loop stops it, or by itself. `end` then gives the file
    /// its last content and says how the piece ended.
    fn file_piece(
        seg_path: PathBuf,
        seen: &Arc<Mutex<Seen>>,
        ends_by_itself: bool,
        end: impl FnOnce(&Path) -> record::PieceResult + Send + 'static,
    ) -> Piece {
        let (report_tx, report_rx) = sync_channel::<PieceReport>(4);
        let stop = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        std::fs::write(&seg_path, "recording").unwrap();
        seen.lock().unwrap().starts.push(started);
        let (stop_w, seen_w, path) = (stop.clone(), seen.clone(), seg_path.clone());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let pic = SystemTime::now();
            seen_w.lock().unwrap().pics.push(pic);
            let _ = report_tx.send(PieceReport::Recording(pic));
            while !ends_by_itself && !stop_w.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
            }
            let result = end(&path);
            seen_w.lock().unwrap().ends.push(Instant::now());
            let _ = report_tx.send(PieceReport::Ended(result));
        });
        Piece { stop, report_rx, seg_path, started, first_pic: None }
    }

    /// The piece's file is closed properly.
    fn ends_well(path: &Path) -> record::PieceResult {
        std::fs::write(path, FINISHED).unwrap();
        Ok(Vec::new())
    }

    fn encoder_error() -> record::PieceResult {
        Err(windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "the encoder broke"))
    }

    /// Run the loop on `control` in a thread of its own; its pieces go to `control\clips`.
    fn spawn_loop(
        control: &Path,
        segment: Duration,
        resolve: impl FnMut() -> WindowNow + Send + 'static,
        start: impl FnMut(HWND, PathBuf) -> Result<Piece, String> + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        let control = control.to_path_buf();
        let dir = control.join("clips");
        std::fs::create_dir_all(&dir).unwrap();
        std::thread::spawn(move || {
            let mut errlog = clip::ErrLog::new(&control);
            run_clip_loop(&control, &dir, 120, segment, "test", &mut errlog, resolve, start);
        })
    }

    fn stop_loop(control: &Path, handle: std::thread::JoinHandle<()>) {
        std::fs::write(control.join(clip::STOP_REQUEST), "").unwrap();
        handle.join().unwrap();
    }

    fn a_window() -> WindowNow {
        WindowNow::Record(HWND(std::ptr::null_mut()))
    }

    /// A `resolve` that answers its first look with a window and every later one with `later`. The
    /// moments it was asked are kept.
    fn window_then(
        later: fn() -> WindowNow,
        looks: &Arc<Mutex<Vec<Instant>>>,
    ) -> impl FnMut() -> WindowNow + Send + 'static {
        let looks = looks.clone();
        move || {
            let mut looks = looks.lock().unwrap();
            looks.push(Instant::now());
            if looks.len() == 1 { a_window() } else { later() }
        }
    }

    /// The lines of clip.log without their time.
    fn log_lines(control: &Path) -> Vec<String> {
        std::fs::read_to_string(control.join("clip.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| line["YYYY-MM-DD HH:MM:SS ".len()..].to_string())
            .collect()
    }

    fn clip_files(control: &Path) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> =
            std::fs::read_dir(control.join("clips")).unwrap().map(|e| e.unwrap().path()).collect();
        files.sort();
        files
    }

    const LONG_WAIT: Duration = Duration::from_secs(20);

    /// A piece that breaks off by itself without a whole file: the file goes, clip.log says why, and
    /// after a pause a new piece starts.
    #[test]
    fn a_piece_that_breaks_off_is_deleted_and_recording_goes_on() {
        let control = temp_folder("loop-breaks-off");
        let seen = Arc::new(Mutex::new(Seen::default()));
        let seen_w = seen.clone();
        let start = move |_hwnd: HWND, seg_path: PathBuf| -> Result<Piece, String> {
            let first = seen_w.lock().unwrap().starts.is_empty();
            Ok(if first {
                file_piece(seg_path, &seen_w, true, |_: &Path| encoder_error())
            } else {
                file_piece(seg_path, &seen_w, false, ends_well)
            })
        };
        let handle = spawn_loop(&control, Duration::from_secs(60), a_window, start);
        let again = clip::wait_until(LONG_WAIT, || seen.lock().unwrap().pics.len() == 2);
        stop_loop(&control, handle);

        assert!(again, "no new piece started after the broken one");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.starts.len(), 2);
        assert!(seen.starts[1] - seen.ends[0] >= RETRY_AFTER, "the new piece did not wait");
        let log = log_lines(&control);
        assert_eq!(log.len(), 1, "got: {log:?}");
        assert!(
            log[0].starts_with("recording failed for window \"test\": the encoder broke"),
            "got: {log:?}"
        );
        // Only the second piece is left, under the name of its first picture.
        assert_eq!(clip_files(&control), [clip::piece_path(&control.join("clips"), seen.pics[1])]);
        let _ = std::fs::remove_dir_all(&control);
    }

    /// The same when the piece breaks while it is being stopped: nothing broken stays on the disk, the
    /// reason is logged, and the stop does not wait for the pause after an error.
    #[test]
    fn a_piece_that_breaks_during_a_stop_is_deleted_and_logged() {
        let control = temp_folder("loop-breaks-at-stop");
        let seen = Arc::new(Mutex::new(Seen::default()));
        let seen_w = seen.clone();
        let start = move |_hwnd: HWND, seg_path: PathBuf| -> Result<Piece, String> {
            Ok(file_piece(seg_path, &seen_w, false, |_: &Path| encoder_error()))
        };
        let handle = spawn_loop(&control, Duration::from_secs(60), a_window, start);
        let running = clip::wait_until(LONG_WAIT, || seen.lock().unwrap().pics.len() == 1);
        stop_loop(&control, handle);
        let done = Instant::now();

        assert!(running, "no piece started");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.starts.len(), 1, "a new piece started after the stop");
        assert!(done - seen.ends[0] < RETRY_AFTER, "the stop waited for the pause after an error");
        let log = log_lines(&control);
        assert_eq!(log.len(), 1, "got: {log:?}");
        assert!(log[0].starts_with("recording failed for window \"test\": "), "got: {log:?}");
        assert!(clip_files(&control).is_empty(), "left: {:?}", clip_files(&control));
        let _ = std::fs::remove_dir_all(&control);
    }

    /// The window closes while a piece runs. "Closed" is logged first and once, though the piece's own
    /// error comes between two looks; the piece runs to its length and, being whole, is kept.
    #[test]
    fn a_closed_window_keeps_the_running_piece_and_is_logged_once() {
        let control = temp_folder("loop-closed");
        let segment = Duration::from_millis(500);
        let seen = Arc::new(Mutex::new(Seen::default()));
        let looks = Arc::new(Mutex::new(Vec::new()));
        let seen_w = seen.clone();
        let start = move |_hwnd: HWND, seg_path: PathBuf| -> Result<Piece, String> {
            Ok(file_piece(seg_path, &seen_w, false, |path: &Path| {
                std::fs::write(path, FINISHED).unwrap();
                encoder_error()
            }))
        };
        let handle = spawn_loop(&control, segment, window_then(|| WindowNow::Closed, &looks), start);
        let looked = clip::wait_until(LONG_WAIT, || looks.lock().unwrap().len() >= 3);
        stop_loop(&control, handle);

        assert!(looked, "the loop did not look at the window again");
        let seen = seen.lock().unwrap();
        let looks = looks.lock().unwrap();
        assert_eq!(seen.starts.len(), 1, "a piece started for a closed window");
        assert!(seen.ends[0] - seen.starts[0] >= segment, "the piece was cut short");
        assert!(looks[2] - seen.ends[0] >= RETRY_AFTER, "the loop did not pause");
        let log = log_lines(&control);
        assert_eq!(log.len(), 2, "got: {log:?}");
        assert_eq!(log[0], "the window \"test\" closed");
        assert!(log[1].starts_with("recording failed for window \"test\": "), "got: {log:?}");
        assert_eq!(clip_files(&control), [clip::piece_path(&control.join("clips"), seen.pics[0])]);
        let _ = std::fs::remove_dir_all(&control);
    }

    /// With `-w`, no window has the title any more. The piece is kept. The line comes twice, because
    /// the piece that ended well in between makes the same error news again.
    #[test]
    fn a_missing_window_keeps_the_running_piece() {
        let control = temp_folder("loop-missing");
        let segment = Duration::from_millis(300);
        let seen = Arc::new(Mutex::new(Seen::default()));
        let looks = Arc::new(Mutex::new(Vec::new()));
        let seen_w = seen.clone();
        let start = move |_hwnd: HWND, seg_path: PathBuf| -> Result<Piece, String> {
            Ok(file_piece(seg_path, &seen_w, false, ends_well))
        };
        let handle = spawn_loop(&control, segment, window_then(|| WindowNow::Missing, &looks), start);
        let looked = clip::wait_until(LONG_WAIT, || looks.lock().unwrap().len() >= 3);
        stop_loop(&control, handle);

        assert!(looked, "the loop did not look for the window again");
        let seen = seen.lock().unwrap();
        let looks = looks.lock().unwrap();
        assert_eq!(seen.starts.len(), 1);
        assert!(seen.ends[0] - seen.starts[0] >= segment, "the piece was cut short");
        assert!(looks[2] - seen.ends[0] >= RETRY_AFTER, "the loop did not pause");
        assert_eq!(log_lines(&control), ["no window matches \"test\""; 2]);
        assert_eq!(clip_files(&control), [clip::piece_path(&control.join("clips"), seen.pics[0])]);
        let _ = std::fs::remove_dir_all(&control);
    }

    /// A minimised window is looked at again after `MINIMIZED_RETRY`, not after the long pause, so
    /// little is lost when the player comes back. Nothing is logged.
    #[test]
    fn recording_goes_on_quickly_once_the_window_is_back() {
        let control = temp_folder("loop-window-back");
        let seen = Arc::new(Mutex::new(Seen::default()));
        let seen_w = seen.clone();
        let start = move |_hwnd: HWND, seg_path: PathBuf| -> Result<Piece, String> {
            Ok(file_piece(seg_path, &seen_w, false, ends_well))
        };
        // Minimised for exactly one look: the second.
        let mut look = 0;
        let resolve = move || {
            look += 1;
            if look == 2 { WindowNow::Minimized } else { a_window() }
        };
        let handle = spawn_loop(&control, Duration::from_millis(300), resolve, start);
        let back = clip::wait_until(LONG_WAIT, || seen.lock().unwrap().starts.len() >= 2);
        stop_loop(&control, handle);

        assert!(back, "recording did not go on");
        let seen = seen.lock().unwrap();
        let pause = seen.starts[1].duration_since(seen.ends[0]);
        assert!(pause >= MINIMIZED_RETRY && pause < RETRY_AFTER, "paused for {pause:?}");
        assert!(log_lines(&control).is_empty(), "got: {:?}", log_lines(&control));
        let _ = std::fs::remove_dir_all(&control);
    }

    /// A save while a piece records: the loop changes pieces at once, so the video holds the moment up
    /// to the save, and the new piece goes on recording and is not part of it.
    #[test]
    fn a_save_holds_the_piece_that_was_recording() {
        let control = temp_folder("loop-save-running");
        let seen = Arc::new(Mutex::new(Seen::default()));
        let seen_w = seen.clone();
        let start = move |_hwnd: HWND, seg_path: PathBuf| -> Result<Piece, String> {
            Ok(file_piece(seg_path, &seen_w, false, ends_well))
        };
        // The length is out of reach, so only the save can change pieces.
        let handle = spawn_loop(&control, Duration::from_secs(60), a_window, start);
        let running = clip::wait_until(LONG_WAIT, || seen.lock().unwrap().pics.len() == 1);
        let answer = clip::ask_to_save(&control, &control.join("saved.mp4"), None, LONG_WAIT);
        let (starts, ends) = {
            let seen = seen.lock().unwrap();
            (seen.starts.clone(), seen.ends.clone())
        };
        stop_loop(&control, handle);

        assert!(running, "no piece started");
        // The fake piece is no real video, so the save copies it into a folder instead of joining it.
        let answer = answer.unwrap();
        assert!(answer.starts_with("saved 1 piece folder(s): "), "got: {answer}");
        assert_eq!((starts.len(), ends.len()), (2, 1), "the save must change pieces once and go on");
        assert!(ends[0] >= starts[1], "a moment between the two pieces was lost");
        let saved: Vec<PathBuf> = std::fs::read_dir(control.join("saved-pieces"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        let first_pic = seen.lock().unwrap().pics[0];
        assert_eq!(saved, [clip::piece_path(&control.join("saved-pieces"), first_pic)]);
        let _ = std::fs::remove_dir_all(&control);
    }

    /// A save that comes while the loop is already ending is still answered, with the last piece in it.
    #[test]
    fn a_save_that_comes_during_a_stop_is_answered() {
        let control = temp_folder("loop-save-at-stop");
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (seen_w, control_w) = (seen.clone(), control.clone());
        let start = move |_hwnd: HWND, seg_path: PathBuf| -> Result<Piece, String> {
            let control = control_w.clone();
            Ok(file_piece(seg_path, &seen_w, false, move |path: &Path| {
                // The piece is being stopped: now the save comes.
                let dest = control.join("saved.mp4");
                std::fs::write(control.join(clip::SAVE_REQUEST), dest.to_str().unwrap()).unwrap();
                ends_well(path)
            }))
        };
        let handle = spawn_loop(&control, Duration::from_secs(60), a_window, start);
        let running = clip::wait_until(LONG_WAIT, || seen.lock().unwrap().pics.len() == 1);
        stop_loop(&control, handle);

        assert!(running, "no piece started");
        let answer = std::fs::read_to_string(control.join("save.done")).expect("no answer to the save");
        assert!(answer.starts_with("saved 1 piece folder(s): "), "got: {answer}");
        assert!(!control.join(clip::SAVE_REQUEST).exists(), "the request must be gone");
        let _ = std::fs::remove_dir_all(&control);
    }

    /// A recorder that cannot be made, once with nothing recording and once as the next piece: each has
    /// its own line in clip.log, its file goes, and the loop pauses before it tries again.
    #[test]
    fn both_failed_starts_are_logged_and_leave_no_file() {
        let control = temp_folder("loop-failed-starts");
        let seen = Arc::new(Mutex::new(Seen::default()));
        let tries = Arc::new(Mutex::new(Vec::new()));
        let (seen_w, tries_w) = (seen.clone(), tries.clone());
        let start = move |_hwnd: HWND, seg_path: PathBuf| -> Result<Piece, String> {
            tries_w.lock().unwrap().push(Instant::now());
            if tries_w.lock().unwrap().len() == 2 {
                return Ok(file_piece(seg_path, &seen_w, false, ends_well));
            }
            // A recorder that fails late has already made its file.
            std::fs::write(&seg_path, "half").unwrap();
            Err("no encoder".to_string())
        };
        let handle = spawn_loop(&control, Duration::from_millis(100), a_window, start);
        let tried = clip::wait_until(LONG_WAIT, || tries.lock().unwrap().len() >= 3);
        stop_loop(&control, handle);

        assert!(tried, "the loop gave up");
        let tries = tries.lock().unwrap();
        assert!(tries[1] - tries[0] >= RETRY_AFTER, "the loop did not pause");
        assert_eq!(
            log_lines(&control),
            [
                "recorder failed to start for window \"test\": no encoder",
                "the next piece could not start for window \"test\": no encoder",
            ]
        );
        let seen = seen.lock().unwrap();
        assert_eq!(clip_files(&control), [clip::piece_path(&control.join("clips"), seen.pics[0])]);
        let _ = std::fs::remove_dir_all(&control);
    }

    /// The next piece ends before its first picture. It is deleted and the old one goes on. clip.log
    /// names the missing picture, not the piece's own error: that is how it is today.
    #[test]
    fn a_next_piece_that_ends_without_a_picture_is_deleted() {
        let control = temp_folder("loop-ends-without-picture");
        let seen = Arc::new(Mutex::new(Seen::default()));
        let tries = Arc::new(AtomicUsize::new(0));
        let (seen_w, tries_w) = (seen.clone(), tries.clone());
        let start = move |_hwnd: HWND, seg_path: PathBuf| -> Result<Piece, String> {
            if tries_w.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(file_piece(seg_path, &seen_w, false, ends_well));
            }
            std::fs::write(&seg_path, "half").unwrap();
            let (report_tx, report_rx) = sync_channel::<PieceReport>(4);
            report_tx.send(PieceReport::Ended(encoder_error())).unwrap();
            Ok(Piece {
                stop: Arc::new(AtomicBool::new(false)),
                report_rx,
                seg_path,
                started: Instant::now(),
                first_pic: None,
            })
        };
        let handle = spawn_loop(&control, Duration::from_millis(100), a_window, start);
        let tried = clip::wait_until(LONG_WAIT, || tries.load(Ordering::SeqCst) >= 2);
        let old_ended = !seen.lock().unwrap().ends.is_empty();
        stop_loop(&control, handle);

        assert!(tried, "no next piece was started");
        assert!(!old_ended, "the old piece was stopped although the next one never recorded");
        assert_eq!(
            log_lines(&control),
            ["the next piece had no first picture for window \"test\""]
        );
        let seen = seen.lock().unwrap();
        assert_eq!(clip_files(&control), [clip::piece_path(&control.join("clips"), seen.pics[0])]);
        let _ = std::fs::remove_dir_all(&control);
    }
}
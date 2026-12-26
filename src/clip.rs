//! Clip-daemon control: the stop handshake and piece naming.
use crate::join::{JoinPiece, VideoKind, join, video_kind};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const STOP_REQUEST: &str = "stop.request";
pub const SAVE_REQUEST: &str = "save.request";
const SAVE_DONE: &str = "save.done";
/// Written by the recorder once it is up, so `clip start` can know it really started.
pub const READY: &str = "ready";
/// While this file is there, the background recorder writes silence instead of the PC's sound.
const SOUND_OFF: &str = "sound.off";

// --- where the clip files live ---

pub fn videos_dir() -> PathBuf {
    let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into());
    Path::new(&home).join("Videos").join("Dub")
}

pub fn clip_dir() -> PathBuf {
    control_dir().join("clips")
}

pub fn control_dir() -> PathBuf {
    let temp = std::env::var("TEMP").unwrap_or_else(|_| ".".into());
    Path::new(&temp).join("dub")
}

pub fn pid_path() -> PathBuf {
    control_dir().join("clip.pid")
}

/// The recorder's hold on `clip.pid`. Until it is dropped, or the process ends in whatever way, nobody
/// else can write to that file or delete it, so Windows itself knows whether a recorder runs.
pub fn hold_pid(pid_file: &Path) -> std::io::Result<File> {
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    let mut tries = 0;
    loop {
        let held = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(1) // FILE_SHARE_READ
            .open(pid_file);
        match held {
            Ok(mut file) => {
                write!(file, "{}", std::process::id())?;
                return Ok(file);
            }
            // `running` may be looking at a file left behind; that takes a moment.
            Err(_) if tries < 10 => tries += 1,
            Err(e) => return Err(e),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// True when a clip recorder runs. One that was killed, by a crash or because the PC was turned off,
/// leaves `clip.pid` and its pieces behind; they are removed here.
pub fn running() -> bool {
    recorder_runs(&pid_path(), &clip_dir())
}

fn recorder_runs(pid_file: &Path, dir: &Path) -> bool {
    match OpenOptions::new().write(true).open(pid_file) {
        // Nobody holds it. While it is open here, no new recorder can take it and lose its pieces.
        Ok(_left) => {
            clear(dir);
            let _ = std::fs::remove_file(pid_file);
            false
        }
        Err(e) => e.raw_os_error() == Some(windows::Win32::Foundation::ERROR_SHARING_VIOLATION.0 as i32),
    }
}

/// End a recorder that does not answer. The number in `clip.pid` is right: only a running recorder
/// holds that file, and it wrote the number itself.
pub fn end_recorder() -> bool {
    use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    let pid = std::fs::read_to_string(pid_path()).ok().and_then(|text| text.parse().ok());
    if let (true, Some(pid)) = (running(), pid) {
        unsafe {
            if let Ok(process) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                let _ = TerminateProcess(process, 1);
                let _ = windows::Win32::Foundation::CloseHandle(process);
            }
        }
    }
    wait_until(Duration::from_secs(5), || !running())
}

/// True when the `stop.request` file exists in `control`.
pub fn stop_requested(control: &Path) -> bool {
    control.join(STOP_REQUEST).exists()
}

/// True when the recorder has said it is up.
pub fn is_ready(control: &Path) -> bool {
    control.join(READY).exists()
}

/// The recorder's answer to a start: write the `ready` file whole, like `save.done`.
pub fn mark_ready(control: &Path) -> std::io::Result<()> {
    write_whole(&control.join(READY), "ready")
}

/// Call `done()` immediately, then every 100 ms. Returns true as soon as `done()` is true,
/// or false once `timeout` has passed.
pub fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = std::time::Instant::now();
    loop {
        if done() {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `seg_<milliseconds since 1970>.mp4` in `dir`.
pub fn piece_path(dir: &Path, now: SystemTime) -> PathBuf {
    let millis = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    dir.join(format!("seg_{millis}.mp4"))
}

/// True when a stop OR a save was asked for.
pub fn requested(control: &Path) -> bool {
    stop_requested(control) || control.join(SAVE_REQUEST).exists()
}

/// Write `text` to a `.part` file, then rename it into place, so a reader polling every
/// 100 ms never sees half a file.
fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    // Its own name for each file: `save.request` and `save.done` may be written at the same moment.
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    std::fs::write(&part, text)?;
    std::fs::rename(&part, path)
}

/// Every `.mp4` in `dir`.
fn pieces(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "mp4")).collect()
}

/// True when `path` was modified at most `buffer_secs` ago, counted in whole seconds. A time that
/// cannot be read is not recent.
fn is_recent(path: &Path, buffer_secs: u64) -> bool {
    let secs = |t: SystemTime| t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).map_or(0, secs);
    secs(SystemTime::now()).saturating_sub(modified) <= buffer_secs
}

/// Delete every piece that is not recent. The single home of the buffer rule.
pub fn prune(dir: &Path, buffer_secs: u64) {
    for path in pieces(dir) {
        if !is_recent(&path, buffer_secs) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Delete every piece. They show the screen and hold the PC's sound, so none stays behind when no
/// recorder runs; `prune(dir, 0)` would keep those of the current second.
pub fn clear(dir: &Path) {
    for path in pieces(dir) {
        let _ = std::fs::remove_file(path);
    }
}

/// Turn the sound of the background recording on or off, also while it runs.
pub fn set_sound(control: &Path, on: bool) -> std::io::Result<()> {
    let file = control.join(SOUND_OFF);
    if !on {
        std::fs::create_dir_all(control)?;
        return std::fs::write(file, "");
    }
    match std::fs::remove_file(file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// True when the background recording must be silent.
pub fn sound_off(control: &Path) -> bool {
    control.join(SOUND_OFF).exists()
}

/// True when the file has a `moov` box. An MP4 is a row of boxes: each starts with a 4-byte
/// big-endian length (these 8 bytes included) and a 4-byte name. Length 1 means the real
/// length is in the next 8 bytes; any other length under 8 means a broken box. Reads only the
/// box heads, never the whole file.
pub fn is_finished(path: &Path) -> bool {
    has_whole_moov(path).unwrap_or(false) // no more boxes, or a read error
}

fn has_whole_moov(path: &Path) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = File::open(path)?;
    let mut start = 0u64;
    loop {
        let mut head = [0u8; 8];
        file.read_exact(&mut head)?;
        let [a, b, c, d, name @ ..] = head;
        let mut box_len = u64::from(u32::from_be_bytes([a, b, c, d]));
        if box_len == 1 {
            let mut long = [0u8; 8];
            file.read_exact(&mut long)?;
            box_len = u64::from_be_bytes(long);
        }
        if box_len < 8 {
            return Ok(false);
        }
        // A made-up length must not wrap round to the start: the loop would never end.
        let end = start.saturating_add(box_len);
        if &name == b"moov" {
            // A moov only counts if the whole box fits: start + length must not go past the end.
            return Ok(end <= file.metadata()?.len());
        }
        // Jump to the next box header.
        start = file.seek(SeekFrom::Start(end))?;
    }
}

/// The recorder's side of a save. `save.request` names the video to make and, in a second
/// line, how many of the last seconds it should hold (everything kept without one). Pieces are
/// taken whole, so the video is up to one piece longer than asked, never shorter. The recent AND
/// finished pieces are joined into it (one video per run of equal picture size), the answer is
/// written into `save.done`, and the request is deleted. The pieces stay in `%TEMP%` and the
/// recorder keeps recording: a save ends the piece, not the recorder.
pub fn answer_save(control: &Path, dir: &Path, buffer_secs: u64, start: SystemTime) {
    let request = control.join(SAVE_REQUEST);
    let Ok(dest_text) = std::fs::read_to_string(&request) else {
        return; // no save asked for
    };
    let _ = std::fs::remove_file(&request);
    let mut lines = dest_text.lines();
    let dest = PathBuf::from(lines.next().unwrap_or("").trim());
    let secs = lines.next().and_then(|s| s.trim().parse().ok()).unwrap_or(buffer_secs).min(buffer_secs);

    // Only this recorder's pieces: those whose first picture is at or after `start`, the time this
    // recorder began. Pieces of an earlier run are older, are not deleted here (they go by age
    // through `prune`), and are left out of the save.
    let keep: Vec<PathBuf> = pieces(dir)
        .into_iter()
        .filter(|p| is_recent(p, secs) && is_finished(p) && piece_start(p) >= start)
        .collect();

    let answer = if keep.is_empty() {
        format!("error: nothing has been recorded yet{}", log_hint(control))
    } else {
        save_videos(&dest, &keep)
    };
    let _ = write_whole(&control.join(SAVE_DONE), &answer);
}

/// The time of a piece's first picture, read from its name `seg_<millis>.mp4`. A name that does
/// not carry a time sorts first, which is harmless: such a piece is already an oddity.
fn piece_start(p: &Path) -> SystemTime {
    p.file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("seg_"))
        .and_then(|m| m.parse::<u64>().ok())
        .map(|m| UNIX_EPOCH + Duration::from_millis(m))
        .unwrap_or(UNIX_EPOCH)
}

/// The first `count` free video names in `folder` for `stem`: `stem.mp4`, then `stem-2.mp4`,
/// `stem-3.mp4`, ... Nothing that already exists is overwritten.
fn free_video_paths(folder: &Path, stem: &str, count: usize) -> Vec<PathBuf> {
    (1u32..)
        .map(|k| folder.join(if k == 1 { format!("{stem}.mp4") } else { format!("{stem}-{k}.mp4") }))
        .filter(|path| !path.exists())
        .take(count)
        .collect()
}

/// Join the pieces into one video per run of equal pictures. Pieces are joined oldest first;
/// a change of size or of encoder means a new H.264 header, so those pieces cannot be joined and a
/// new video begins. A run whose join fails has its half video deleted and its pieces copied into a folder,
/// so a saved moment is never lost.
fn save_videos(dest: &Path, keep: &[PathBuf]) -> String {
    let mut sorted: Vec<JoinPiece> =
        keep.iter().map(|p| JoinPiece { path: p.clone(), start: piece_start(p) }).collect();
    sorted.sort_by_key(|p| p.start);

    let mut groups: Vec<(VideoKind, Vec<JoinPiece>)> = Vec::new();
    for p in sorted {
        let kind = video_kind(&p.path).unwrap_or_default();
        match groups.last_mut() {
            Some((last, g)) if *last == kind => g.push(p),
            _ => groups.push((kind, vec![p])),
        }
    }

    let folder = dest.parent().unwrap_or(Path::new("."));
    // The join writes the video into `folder`, and on a new PC `Videos\Dub` itself is missing,
    // so make it before the first join; without it the first save gives pieces.
    let _ = std::fs::create_dir_all(folder);
    let stem = dest
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip")
        .to_string();
    let outs = free_video_paths(folder, &stem, groups.len());

    let mut vids: Vec<String> = Vec::new();
    let mut piece_folds: Vec<String> = Vec::new();
    let mut lost: Vec<String> = Vec::new();
    for ((_, group), out) in groups.into_iter().zip(outs) {
        match join(&group, &out) {
            Ok(dur) => vids.push(format!("{} ({:.1}s)", out.display(), dur.as_secs_f64())),
            Err(e) => {
                let _ = std::fs::remove_file(&out); // the half video, if any
                let fallback = folder.join(format!("{}-pieces", stem));
                match std::fs::create_dir_all(&fallback).and_then(|_| copy_pieces(&fallback, &group))
                {
                    Ok(n) => piece_folds.push(format!(
                        "{} ({} piece(s), could not join: {})",
                        fallback.display(),
                        n,
                        e
                    )),
                    Err(ce) => lost.push(format!(
                        "{} could not be joined ({}) and its pieces could not be copied ({})",
                        out.display(),
                        e,
                        ce
                    )),
                }
            }
        }
    }

    // The answer says what was really made. `ask_to_save` turns an answer that begins with
    // "error: " into exit code 1, so a run that became neither a video nor a folder of pieces -
    // its moment lost - must begin with "error: ".
    let mut counts = Vec::new();
    if !vids.is_empty() {
        counts.push(format!("{} video(s)", vids.len()));
    }
    if !piece_folds.is_empty() {
        counts.push(format!("{} piece folder(s)", piece_folds.len()));
    }
    let made = [vids, piece_folds].concat().join(", ");
    if lost.is_empty() {
        return format!("saved {}: {}", counts.join(" and "), made);
    }
    let rest = if made.is_empty() { String::new() } else { format!("; saved {made}") };
    format!("error: {} run(s) saved nothing: {}{}", lost.len(), lost.join("; "), rest)
}

fn copy_pieces(dest: &Path, pieces: &[JoinPiece]) -> std::io::Result<usize> {
    let mut n = 0;
    for JoinPiece { path, .. } in pieces {
        if let Some(name) = path.file_name() {
            std::fs::copy(path, dest.join(name))?;
            n += 1;
        }
    }
    Ok(n)
}

/// The caller's side of a save: ask the recorder to copy the recent pieces into `dest`, wait
/// for its answer, and return it. `save.done` is written whole by the recorder, so reading it
/// never sees half a file.
pub fn ask_to_save(control: &Path, dest: &Path, secs: Option<u64>, timeout: Duration) -> anyhow::Result<String> {
    let done = control.join(SAVE_DONE);
    let request = control.join(SAVE_REQUEST);
    let _ = std::fs::remove_file(&done);
    let secs = secs.map(|s| s.to_string()).unwrap_or_default();
    write_whole(&request, &format!("{}\n{secs}", dest.to_string_lossy()))?;

    if !wait_until(timeout, || done.exists()) {
        let _ = std::fs::remove_file(&request);
        anyhow::bail!("no answer from the clip recorder; nothing was saved");
    }

    let answer = std::fs::read_to_string(&done)?;
    let _ = std::fs::remove_file(&done);
    let answer = answer.trim().to_string();
    if let Some(rest) = answer.strip_prefix("error: ") {
        anyhow::bail!("{}", rest);
    }
    Ok(answer)
}

// --- clip.log: the background recorder's witness ---

const LOG_MAX: u64 = 1_000_000;
const LOG_KEEP: u64 = 500_000;

/// The end of an error message: points the user at the recorder's log if there is one to look at,
/// never at a missing file.
pub fn log_hint(control: &Path) -> String {
    let log = control.join("clip.log");
    if log.exists() { format!(" - see {}", log.display()) } else { String::new() }
}

/// The recorder's error log: one line per error, newest at the bottom, capped in size, and the
/// same error twice in a row written once. A quiet log means all is well.
pub struct ErrLog {
    path: PathBuf,
    last: Option<String>,
}

impl ErrLog {
    pub fn new(control: &Path) -> ErrLog {
        ErrLog {
            path: control.join("clip.log"),
            last: None,
        }
    }

    /// Record an error. Identical to the previous one (with no success between) is skipped.
    pub fn error(&mut self, msg: &str) {
        if self.last.as_deref() == Some(msg) {
            return;
        }
        self.last = Some(msg.to_string());
        append_line(&self.path, &format!("{} {}", now_stamp(), msg));
    }

    /// A good run resets the dedup, so the same error after a success is news again.
    pub fn success(&mut self) {
        self.last = None;
    }
}

fn append_line(path: &Path, line: &str) {
    use std::io::Write;
    // The log's own folder may not exist yet (the daemon can be the first thing to run), so make
    // it. The log is a witness, not a dependency: if it still cannot be written, the recorder goes on.
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Keep it from growing past about 1 MB by keeping only the newest part.
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > LOG_MAX {
            trim_to_newest(path, LOG_KEEP);
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}", line);
    }
}

fn trim_to_newest(path: &Path, keep: u64) {
    if let Ok(data) = std::fs::read(path) {
        if (data.len() as u64) <= keep {
            return;
        }
        let start = data.len() - keep as usize;
        // Start at the next line boundary so we never begin mid-line.
        let start = match data[start..].iter().position(|&b| b == b'\n') {
            Some(p) => start + p + 1,
            None => start,
        };
        let _ = std::fs::write(path, &data[start..]);
    }
}

/// Current local time as "YYYY-MM-DD HH:MM:SS", straight from the system clock, so the log reads
/// in the time the user lives by.
fn now_stamp() -> String {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let st = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_recorder_that_was_killed_does_not_count_as_running() {
        let dir = std::env::temp_dir().join("dub-test-killed-recorder");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (pid, piece) = (dir.join("clip.pid"), dir.join("seg_1.mp4"));
        assert!(!recorder_runs(&pid, &dir));

        let held = hold_pid(&pid).unwrap();
        std::fs::write(&piece, "x").unwrap();
        assert!(recorder_runs(&pid, &dir) && piece.exists());
        assert_eq!(std::fs::read_to_string(&pid).unwrap(), std::process::id().to_string());
        // Nobody can take it over or delete it, a second recorder included.
        assert!(std::fs::remove_file(&pid).is_err());
        assert!(hold_pid(&pid).is_err());
        assert!(recorder_runs(&pid, &dir) && piece.exists());

        // The recorder is gone, however it ended and whatever is left in the file.
        drop(held);
        assert!(!recorder_runs(&pid, &dir));
        assert!(!pid.exists() && !piece.exists());
        for left in ["", "\0\0\0\0", &std::process::id().to_string()] {
            std::fs::write(&pid, left).unwrap();
            assert!(!recorder_runs(&pid, &dir), "{left:?}");
            assert!(!pid.exists());
        }
        drop(hold_pid(&pid).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pieces_of_two_encoders_become_two_videos() {
        let dir = std::env::temp_dir().join("dub-test-two-encoders");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let keep: Vec<PathBuf> = [true, true, false]
            .iter()
            .enumerate()
            .map(|(i, card)| {
                let p = dir.join(format!("seg_{}.mp4", 1000 * (i + 1)));
                crate::join::tests::build_piece_with(&p, 30, *card);
                p
            })
            .collect();
        let answer = save_videos(&dir.join("out.mp4"), &keep);
        assert!(dir.join("out.mp4").exists() && dir.join("out-2.mp4").exists(), "{answer}");
        assert!(!dir.join("out-3.mp4").exists(), "{answer}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_request_ends_the_wait_early() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("clip-test-stop");
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(dir.join(STOP_REQUEST));

        // No file: a 300 ms wait returns false.
        assert!(!wait_until(Duration::from_millis(300), || stop_requested(&dir)));

        // A thread writes the file after 300 ms; a 10 s wait returns true in under 3 s.
        let d = dir.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            std::fs::write(d.join(STOP_REQUEST), "").unwrap();
        });
        let start = std::time::Instant::now();
        assert!(wait_until(Duration::from_secs(10), || stop_requested(&dir)));
        assert!(start.elapsed() < Duration::from_secs(3));

        let _ = std::fs::remove_file(dir.join(STOP_REQUEST));
    }

    #[test]
    fn pieces_one_ms_apart_get_different_names() {
        let t5000 = UNIX_EPOCH + Duration::from_millis(5000);
        let t5001 = UNIX_EPOCH + Duration::from_millis(5001);
        assert_eq!(
            piece_path(Path::new("/tmp"), t5000).file_name().unwrap(),
            "seg_5000.mp4"
        );
        assert_eq!(
            piece_path(Path::new("/tmp"), t5001).file_name().unwrap(),
            "seg_5001.mp4"
        );
    }

    fn box_with_len(name: &[u8; 4], len: u32) -> [u8; 12] {
        let mut b = [0u8; 12];
        b[0..4].copy_from_slice(&len.to_be_bytes());
        b[4..8].copy_from_slice(name);
        b
    }

    fn box12(name: &[u8; 4]) -> [u8; 12] {
        box_with_len(name, 12)
    }

    fn pack(boxes: &[&[u8; 12]]) -> Vec<u8> {
        let mut v = Vec::new();
        for &b in boxes {
            v.extend_from_slice(b);
        }
        v
    }

    #[test]
    fn a_box_with_a_made_up_length_ends_the_search() {
        let file = std::env::temp_dir().join("dub-test-huge-box.mp4");
        let mut bytes = vec![0, 0, 0, 16];
        bytes.extend(b"ftyp\0\0\0\0\0\0\0\0");
        bytes.extend([0, 0, 0, 1]);
        bytes.extend(b"free");
        bytes.extend((u64::MAX - 15).to_be_bytes()); // 16 + this wraps round to 0
        std::fs::write(&file, bytes).unwrap();
        assert!(!is_finished(&file));
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn clear_leaves_no_piece_and_sound_is_remembered() {
        let dir = std::env::temp_dir().join("dub-test-clear");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(piece_path(&dir, SystemTime::now()), "x").unwrap();
        clear(&dir);
        assert!(pieces(&dir).is_empty());
        set_sound(&dir, true).unwrap(); // already on
        set_sound(&dir, false).unwrap();
        assert!(sound_off(&dir));
        set_sound(&dir, true).unwrap();
        assert!(!sound_off(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_copies_only_recent_finished_pieces() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/clip-test-save");
        let control = root.join("control");
        let clips = root.join("clips");
        let dest = root.join("saved.mp4");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&clips).unwrap();
        std::fs::create_dir_all(&control).unwrap();

        // good.mp4: ftyp, mdat, moov -> finished and recent
        std::fs::write(
            clips.join("good.mp4"),
            pack(&[&box12(b"ftyp"), &box12(b"mdat"), &box12(b"moov")]),
        )
        .unwrap();
        // broken.mp4: ftyp, mdat -> no moov
        std::fs::write(
            clips.join("broken.mp4"),
            pack(&[&box12(b"ftyp"), &box12(b"mdat")]),
        )
        .unwrap();
        // old.mp4: ftyp, moov -> finished but old
        std::fs::write(clips.join("old.mp4"), pack(&[&box12(b"ftyp"), &box12(b"moov")])).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(clips.join("old.mp4"))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
        // earlier.mp4: finished and still kept, but from before the 10 seconds asked for
        std::fs::write(clips.join("earlier.mp4"), pack(&[&box12(b"ftyp"), &box12(b"moov")])).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(clips.join("earlier.mp4"))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(20))
            .unwrap();
        // cut.mp4: a moov box that promises 1000 bytes but the file ends after 12
        std::fs::write(
            clips.join("cut.mp4"),
            pack(&[&box_with_len(b"ftyp", 12), &box_with_len(b"moov", 1000)]),
        )
        .unwrap();

        // The recorder thread: wait for a save request, then answer it.
        let control2 = control.clone();
        let clips2 = clips.clone();
        let recorder = std::thread::spawn(move || {
            wait_until(Duration::from_secs(5), || requested(&control2));
            answer_save(&control2, &clips2, 30, UNIX_EPOCH);
        });

        let answer = ask_to_save(&control, &dest, Some(10), Duration::from_secs(5)).unwrap();
        // These fake pieces are not real videos, so the join fails and the pieces are copied into
        // a folder instead; that is what this test is about: only the recent, finished one. The
        // answer is honest: there is no video, only a folder of pieces.
        assert!(answer.starts_with("saved 1 piece folder(s)"), "got: {}", answer);
        let mut saved: Vec<String> = std::fs::read_dir(root.join("saved-pieces"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        saved.sort();
        assert_eq!(saved, vec!["good.mp4".to_string()], "saved: {:?}", saved);
        recorder.join().unwrap();
    }

    #[test]
    fn save_says_so_when_there_is_nothing() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/clip-test-save-empty");
        let control = root.join("control");
        let clips = root.join("clips");
        let dest = root.join("saved");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&clips).unwrap();
        std::fs::create_dir_all(&control).unwrap();

        let control2 = control.clone();
        let clips2 = clips.clone();
        let recorder = std::thread::spawn(move || {
            wait_until(Duration::from_secs(5), || requested(&control2));
            answer_save(&control2, &clips2, 30, UNIX_EPOCH);
        });

        let err = ask_to_save(&control, &dest, None, Duration::from_secs(5)).unwrap_err();
        assert_eq!(err.to_string(), "nothing has been recorded yet");
        assert!(!dest.exists(), "destination folder should not be created");
        recorder.join().unwrap();
    }

    #[test]
    fn a_save_into_a_folder_that_does_not_exist_yet_makes_it() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/clip-test-save-newfolder");
        let control = root.join("control");
        let clips = root.join("clips");
        // The folder `newfolder` does not exist yet; on a new PC `Videos\Dub` is missing too.
        let dest = root.join("newfolder").join("saved.mp4");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&clips).unwrap();
        std::fs::create_dir_all(&control).unwrap();

        // A real piece, so the join can succeed once the folder has been made.
        crate::join::tests::build_piece(&clips.join("seg_1000.mp4"), 30);

        let control2 = control.clone();
        let clips2 = clips.clone();
        let recorder = std::thread::spawn(move || {
            wait_until(Duration::from_secs(5), || requested(&control2));
            answer_save(&control2, &clips2, 30, UNIX_EPOCH);
        });

        let answer = ask_to_save(&control, &dest, None, Duration::from_secs(5)).unwrap();
        assert!(answer.starts_with("saved 1 video(s)"), "got: {}", answer);
        assert!(dest.exists(), "the video should be in the new folder");
        recorder.join().unwrap();
    }

    #[test]
    fn a_run_that_is_neither_joined_nor_copied_is_an_error() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/clip-test-save-lost");
        let control = root.join("control");
        let clips = root.join("clips");
        let dest = root.join("saved.mp4");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&clips).unwrap();
        std::fs::create_dir_all(&control).unwrap();

        // A piece that looks finished (a moov box) but whose video data is garbage, so the join
        // fails. No real broken disk is needed to make the copy fail: the pieces folder is made a
        // file, so `create_dir_all` on it fails and the run is lost.
        std::fs::write(
            clips.join("seg_0.mp4"),
            pack(&[&box12(b"ftyp"), &box12(b"mdat"), &box12(b"moov")]),
        )
        .unwrap();
        std::fs::write(root.join("saved-pieces"), b"not a folder").unwrap();

        let control2 = control.clone();
        let clips2 = clips.clone();
        let recorder = std::thread::spawn(move || {
            wait_until(Duration::from_secs(5), || requested(&control2));
            answer_save(&control2, &clips2, 30, UNIX_EPOCH);
        });

        // `ask_to_save` turns an "error: " answer into an Err, which is what gives exit code 1.
        let err = ask_to_save(&control, &dest, None, Duration::from_secs(5)).unwrap_err();
        assert!(
            err.to_string().starts_with("1 run(s) saved nothing"),
            "got: {}",
            err
        );
        recorder.join().unwrap();
    }

    #[test]
    fn a_save_holds_only_pieces_from_this_recorder_run() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/clip-test-save-own-run");
        let control = root.join("control");
        let clips = root.join("clips");
        let dest = root.join("saved.mp4");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&clips).unwrap();
        std::fs::create_dir_all(&control).unwrap();

        // Two finished, young pieces: an old one from an earlier run (its first picture at 1 s) and
        // a new one from this run (60 s). Both are young files, so only the name tells them apart.
        std::fs::write(
            clips.join("seg_1000.mp4"),
            pack(&[&box12(b"ftyp"), &box12(b"mdat"), &box12(b"moov")]),
        )
        .unwrap();
        std::fs::write(
            clips.join("seg_60000.mp4"),
            pack(&[&box12(b"ftyp"), &box12(b"mdat"), &box12(b"moov")]),
        )
        .unwrap();

        // This recorder began at 30 s: the old piece (1 s) is from an earlier run, the new one
        // (60 s) is this run's. The old piece is not deleted; it is just left out of the save.
        let start = UNIX_EPOCH + Duration::from_secs(30);

        let control2 = control.clone();
        let clips2 = clips.clone();
        let recorder = std::thread::spawn(move || {
            wait_until(Duration::from_secs(5), || requested(&control2));
            answer_save(&control2, &clips2, 30, start);
        });

        let answer = ask_to_save(&control, &dest, None, Duration::from_secs(5)).unwrap();
        // The fake pieces are not real videos, so the join fails and the pieces are copied; the
        // save holds only this run's piece.
        assert!(answer.starts_with("saved 1 piece folder(s)"), "got: {}", answer);
        let mut saved: Vec<String> = std::fs::read_dir(root.join("saved-pieces"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        saved.sort();
        assert_eq!(saved, vec!["seg_60000.mp4".to_string()], "saved: {:?}", saved);
        // The old piece is still there, untouched, to go by age through prune.
        assert!(clips.join("seg_1000.mp4").exists(), "the old piece should not be deleted");
        recorder.join().unwrap();
    }

    #[test]
    fn same_error_twice_is_written_once() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/clip-test-log");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut log = ErrLog::new(&root);

        log.error("no window matches\"game\"");
        log.error("no window matches\"game\"");
        log.error("no window matches\"game\"");
        let content = std::fs::read_to_string(root.join("clip.log")).unwrap();
        assert_eq!(content.lines().count(), 1, "same error three times should be one line");

        log.error("something else");
        let content = std::fs::read_to_string(root.join("clip.log")).unwrap();
        assert_eq!(content.lines().count(), 2, "a different error is new news");
    }

    #[test]
    fn log_does_not_grow_forever() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/clip-test-log-big");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut log = ErrLog::new(&root);

        // Far more than 1 MB of distinct errors, so the cap must kick in.
        for i in 0..30_000 {
            log.error(&format!("error {} padding {}", i, "x".repeat(40)));
        }
        let size = std::fs::metadata(root.join("clip.log")).unwrap().len();
        assert!(size <= 1_100_000, "log grew to {} bytes", size);
        let content = std::fs::read_to_string(root.join("clip.log")).unwrap();
        assert!(
            content.contains("error 29999"),
            "the newest error must survive the trim"
        );
    }

    #[test]
    fn log_creates_its_own_folder() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/clip-test-log-missing");
        let _ = std::fs::remove_dir_all(&root);
        // root does NOT exist yet - the daemon can be the first thing to run, so the log must
        // make its own folder.
        let mut log = ErrLog::new(&root);
        log.error("first failure");
        let content = std::fs::read_to_string(root.join("clip.log")).unwrap();
        assert!(content.contains("first failure"), "the log must create its folder");
    }

    /// An own empty folder for one test.
    pub(crate) fn temp_folder(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join(format!("clip-test-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// With nothing to save, the answer names clip.log when there is one, and only then.
    #[test]
    fn an_empty_save_points_at_the_log_only_if_there_is_one() {
        let control = temp_folder("save-hint");
        let clips = control.join("clips");
        let answer = || {
            std::fs::write(control.join(SAVE_REQUEST), "saved.mp4\n30").unwrap();
            answer_save(&control, &clips, 120, UNIX_EPOCH);
            assert!(!control.join(SAVE_REQUEST).exists(), "the request must be gone");
            std::fs::read_to_string(control.join(SAVE_DONE)).unwrap()
        };
        assert_eq!(answer(), "error: nothing has been recorded yet");
        let log = control.join("clip.log");
        std::fs::write(&log, "a line\n").unwrap();
        assert_eq!(answer(), format!("error: nothing has been recorded yet - see {}", log.display()));
        let _ = std::fs::remove_dir_all(&control);
    }

    /// `is_finished` on hand-made files: long lengths, broken lengths, and a `moov` that just fits.
    #[test]
    fn is_finished_reads_every_kind_of_box_length() {
        let dir = temp_folder("box-lengths");
        let file = dir.join("boxes.mp4");
        let finished = |bytes: &[u8]| {
            std::fs::write(&file, bytes).unwrap();
            is_finished(&file)
        };
        // A box of 24 bytes whose length stands in the 8 bytes after its name.
        let mut long = vec![0u8, 0, 0, 1];
        long.extend(b"mdat");
        long.extend(24u64.to_be_bytes());
        long.extend([0u8; 8]);
        assert!(!finished(&long), "no moov yet");
        let with_moov = [long.as_slice(), b"\0\0\0\x08moov"].concat();
        assert!(finished(&with_moov), "the moov after a long box was not found");

        // A moov with a long length: whole, then one byte short.
        let mut long_moov = vec![0u8, 0, 0, 1];
        long_moov.extend(b"moov");
        long_moov.extend(17u64.to_be_bytes());
        assert!(!finished(&long_moov), "a moov one byte short is not whole");
        long_moov.push(0);
        assert!(finished(&long_moov));

        assert!(!finished(b""), "an empty file");
        assert!(!finished(b"\0\0\0\x08moo"), "a file that ends in a box head");
        assert!(!finished(b"\0\0\0\0moov"), "length 0");
        assert!(!finished(b"\0\0\0\x07moov"), "a length under 8");
        assert!(!finished(b"\0\0\0\x01moov\0\0\0\0\0\0\0\x07"), "a long length under 8");
        assert!(!finished(b"\0\0\0\x01moov"), "a long length that is missing");
        assert!(!is_finished(&dir.join("missing.mp4")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The four answers of a save, word for word: the terminal prints them, and one that lost a moment
    /// must begin with "error: ". The broken piece comes first, so it is given the first name.
    #[test]
    fn a_save_says_what_was_really_made() {
        crate::record::com_init_mt(); // this thread reads videos, as the recorder's does
        let root = temp_folder("save-answers");
        let broken = root.join("seg_1000.mp4");
        let whole = root.join("seg_90000.mp4");
        std::fs::write(&broken, pack(&[&box12(b"ftyp"), &box12(b"mdat"), &box12(b"moov")])).unwrap();
        crate::join::tests::build_piece(&whole, 30);
        let shown = |folder: &str, name: &str| root.join(folder).join(name).display().to_string();

        // Only a video.
        let answer = save_videos(&root.join("a").join("x.mp4"), std::slice::from_ref(&whole));
        assert!(answer.starts_with(&format!("saved 1 video(s): {} (", shown("a", "x.mp4"))), "got: {answer}");
        assert!(answer.ends_with("s)"), "got: {answer}");

        // Only a folder of pieces; the half video is gone.
        let answer = save_videos(&root.join("b").join("x.mp4"), std::slice::from_ref(&broken));
        let folder = format!("{} (1 piece(s), could not join: ", shown("b", "x-pieces"));
        assert!(answer.starts_with(&format!("saved 1 piece folder(s): {folder}")), "got: {answer}");
        assert!(!root.join("b").join("x.mp4").exists());

        // Both: the video is named first, though its piece is the later one. The order asked in does
        // not count.
        let both = [whole.clone(), broken.clone()];
        let answer = save_videos(&root.join("c").join("x.mp4"), &both);
        let video = format!("{} (", shown("c", "x-2.mp4"));
        let folder = format!(", {} (1 piece(s), could not join: ", shown("c", "x-pieces"));
        assert!(answer.starts_with(&format!("saved 1 video(s) and 1 piece folder(s): {video}")), "got: {answer}");
        assert!(answer.contains(&folder), "got: {answer}");
        assert!(root.join("c").join("x-2.mp4").exists());
        assert!(root.join("c").join("x-pieces").join("seg_1000.mp4").exists());

        // One moment lost: a file is in the way of the folder. The video that was made is still named.
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::write(root.join("d").join("x-pieces"), "not a folder").unwrap();
        let answer = save_videos(&root.join("d").join("x.mp4"), &both);
        let lost = format!("error: 1 run(s) saved nothing: {} could not be joined (", shown("d", "x.mp4"));
        assert!(answer.starts_with(&lost), "got: {answer}");
        assert!(answer.contains(") and its pieces could not be copied ("), "got: {answer}");
        assert!(answer.contains(&format!("); saved {} (", shown("d", "x-2.mp4"))), "got: {answer}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Names already taken are skipped, also one in the middle, so no saved video is overwritten.
    #[test]
    fn a_taken_video_name_is_never_used_again() {
        let dir = temp_folder("free-names");
        let names = |count| -> Vec<String> {
            free_video_paths(&dir, "x", count)
                .iter()
                .map(|p| p.strip_prefix(&dir).unwrap().display().to_string())
                .collect()
        };
        assert_eq!(names(2), ["x.mp4", "x-2.mp4"]);
        std::fs::write(dir.join("x.mp4"), "").unwrap();
        assert_eq!(names(2), ["x-2.mp4", "x-3.mp4"]);
        std::fs::write(dir.join("x-3.mp4"), "").unwrap();
        assert_eq!(names(3), ["x-2.mp4", "x-4.mp4", "x-5.mp4"]);
        assert!(names(0).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The age of a piece counts in whole seconds: one of 30.9 seconds is still among the last 30.
    #[test]
    fn a_pieces_age_counts_in_whole_seconds() {
        let dir = temp_folder("age");
        let path = piece_path(&dir, UNIX_EPOCH);
        std::fs::write(&path, "x").unwrap();
        let second = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        // Changed exactly at a full second, 30 before the current one. Tried again if the clock
        // reaches the next second in between.
        let (in_30, in_29) = loop {
            let now = second();
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(UNIX_EPOCH + Duration::from_secs(now - 30)).unwrap();
            drop(file);
            let answers = (is_recent(&path, 30), is_recent(&path, 29));
            if second() == now {
                break answers;
            }
        };
        assert!(in_30, "a piece in its 30th second must be kept");
        assert!(!in_29);
        assert!(!is_recent(&dir.join("missing.mp4"), 30), "a file that is not there is not recent");
        prune(&dir, 60);
        assert!(path.exists(), "prune took a piece that is still kept");
        prune(&dir, 10);
        assert!(!path.exists(), "prune left a piece that is too old");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
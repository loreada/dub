//! The recorder: WGC video + WASAPI loopback audio -> H.264/AAC MP4.
//! Mirrors the Game Bar's BcastDVRBroker engine, minus the broker service.
use crate::capture::CaptureSource;
use crate::d3d::{Gpu, bgra_desc, create_texture};
use crate::mf::{Graph, make_sample, make_texture_sample};
use crate::wasapi::{pwstr_to_string, Loopback};
use windows::Win32::Media::Audio::{
    eMultimedia, eRender, IMMDevice, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR,
    AUDCLNT_E_DEVICE_INVALIDATED,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::IsWindow;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BOX, D3D11_TEXTURE2D_DESC,
    D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_RATIONAL,
};
use windows::Win32::Media::MediaFoundation::{IMFSample, IMFSinkWriter};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::core::{BOOL, Interface, Result};

/// COM interfaces are `!Send` by default; our worker threads own clones of them,
/// so we wrap them in a newtype that opts into `Send`. Single-owner-per-thread by
/// construction, so this is sound here.
pub(crate) struct SendWrap<T>(pub(crate) T);
unsafe impl<T> Send for SendWrap<T> {}
impl<T> SendWrap<T> {
    #[inline]
    pub(crate) fn into_inner(self) -> T {
        self.0
    }
}

/// One span during which the sound device was missing. A device that drops and returns twice
/// gives two of these, so the report names each gap instead of one misleading long span.
#[derive(Clone, Debug)]
pub struct SoundGap {
    /// Seconds from the start of the recording when the sound went missing.
    pub start_secs: f64,
    /// Seconds from the start when it came back; closed to the end of the thread if it never did.
    pub end_secs: f64,
    /// Why the sound was missing.
    pub reason: String,
}

/// What a clip piece reports to whoever started it. `Recording` carries the time of the piece's
/// first picture, so the loop can name the file after it and trust the piece is really capturing
/// before it stops the previous one; `Ended` carries however `run()` finished.
#[derive(Debug)]
pub enum PieceReport {
    Recording(SystemTime),
    Ended(Result<Vec<SoundGap>>),
}

/// The result a piece's `run()` gives, so the clip loop can name it without repeating `windows::core`.
pub type PieceResult = Result<Vec<SoundGap>>;

/// Summarise the gaps for the caller: nothing for none, one line for one, and for many the first
/// five named with their times plus the count and total of the rest, so a bad cable making fifty
/// gaps does not print fifty lines but still says where the first few were.
pub fn format_gaps(gaps: &[SoundGap]) -> String {
    if gaps.is_empty() {
        return String::new();
    }
    let named: Vec<String> = gaps
        .iter()
        .take(5)
        .map(|g| format!("from {:.1}s to {:.1}s ({})", g.start_secs, g.end_secs, g.reason))
        .collect();
    let mut text = format!("sound missing {}", named.join("; "));
    if gaps.len() > named.len() {
        let total: f64 = gaps.iter().map(|g| g.end_secs - g.start_secs).sum();
        text += &format!("; and {} more, {total:.1}s in total", gaps.len() - named.len());
    }
    text
}

/// The reason a device was lost, with the likely errors in words. An unplugged
/// headset gives AUDCLNT_E_DEVICE_INVALIDATED (0x88890004); anything else keeps its own text.
fn device_reason(e: &windows::core::Error) -> String {
    if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
        "the sound device was disconnected (0x88890004)".to_string()
    } else {
        e.to_string()
    }
}

/// The slice of a sound device the audio loop uses, so a test can drive it to fail without a real
/// device. `next_packet_size` returning an Err, or `grab` returning an Err, both mean the device
/// is gone; the loop then writes silence and rebuilds the default device about once a second.
pub trait SoundDevice {
    /// Bytes of packets available now; 0 means nothing is playing; an Err means the device is gone.
    fn next_packet_size(&mut self) -> Result<u32>;
    /// One buffer as owned PCM bytes, the frame count, and the packet's age in 100 ns units: how long
    /// it waited in the device's buffer before being grabbed. 0 means fresh or untimestamped.
    fn grab(&mut self) -> Result<(Vec<u8>, u32, i64)>;
    /// Hand the buffer back to the device.
    fn release(&mut self, frames: u32);
    /// Stop the device.
    fn stop(&mut self);
    /// Whether this device is still the default render endpoint. `Ok(false)` means the default moved,
    /// so the loop should open the new default; `Err` means Windows can't name the default right now,
    /// so the loop keeps this device and asks again at the next check.
    fn still_default(&mut self) -> Result<bool>;
}

pub type SoundDeviceBox = Box<dyn SoundDevice + Send>;

/// The background recorder sets it while "Sound off" is chosen: the PC's sound is written as silence.
pub static SILENT: AtomicBool = AtomicBool::new(false);

/// The real sound device: a WASAPI loopback on the default render endpoint.
impl SoundDevice for Loopback {
    fn next_packet_size(&mut self) -> Result<u32> {
        unsafe { self.capture.GetNextPacketSize() }
    }
    fn grab(&mut self) -> Result<(Vec<u8>, u32, i64)> {
        unsafe {
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut qpos = 0u64;
            self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpos))?;
            let has = |flag: i32| flags & flag as u32 != 0;
            let silent = has(AUDCLNT_BUFFERFLAGS_SILENT.0) || frames == 0 || SILENT.load(Ordering::Relaxed);
            let byte_len = frames as usize * Loopback::BLOCK_ALIGN as usize;
            let bytes = if silent {
                vec![0u8; byte_len]
            } else {
                std::slice::from_raw_parts(data, byte_len).to_vec()
            };
            // The packet's age: how long it waited in the device's buffer. If Windows could not time
            // this packet, it counts as fresh. qpos is already in 100 ns units on the same clock as
            // now_100ns.
            let age = if has(AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0) {
                0
            } else {
                (now_100ns() - qpos as i64).max(0)
            };
            Ok((bytes, frames, age))
        }
    }
    fn release(&mut self, frames: u32) {
        let _ = unsafe { self.capture.ReleaseBuffer(frames) };
    }
    fn stop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
    fn still_default(&mut self) -> Result<bool> {
        unsafe {
            // Ask Windows for the default endpoint again, with the same two values the device was
            // opened with. Two devices are the same when their ids are the same.
            let current: IMMDevice =
                self.enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
            let id = pwstr_to_string(current.GetId()?);
            Ok(id == self.device_id)
        }
    }
}

pub struct Recorder {
    gpu: Gpu,
    source: CaptureSource,
    graph: Graph,
    loopback: Option<Loopback>,
    stop: Arc<AtomicBool>,
    enc_w: u32,
    enc_h: u32,
}

/// The wall clock in 100 ns units, the same units as a WASAPI packet's capture time (`qpos`).
fn now_100ns() -> i64 {
    let (mut freq, mut count) = (0i64, 0i64);
    let _ = unsafe { QueryPerformanceFrequency(&mut freq) };
    let _ = unsafe { QueryPerformanceCounter(&mut count) };
    (count as i128 * 10_000_000 / freq as i128) as i64
}

pub(crate) fn com_init_mt() {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok();
}

/// A thread that did nothing for this long was not slow: the PC slept, or the program was frozen. The
/// recording ends there, for the missing hours would all have to be filled.
const SLEPT: Duration = Duration::from_secs(10);

/// How far the pictures may be behind the clock before some are left out. The writer was measured to stop
/// taking sound that is 1.7 to 2.8 s ahead of the picture, and then it waits for ever.
const BEHIND: Duration = Duration::from_millis(500);

/// Write silence when the track is behind the moment the sound being placed was captured by more than
/// one packet, so the counter never lags far behind and a sound that starts later is not placed early.
/// `age` is how old the packet about to be placed is, in 100 ns units: silence is written up to the
/// packet's capture time, not up to now, so a packet that waited in the device's buffer during a stall
/// is not counted as missing time twice. A device delivers in packets of a few milliseconds, and
/// between two packets the track is always a little behind with nothing missing; `threshold` is one
/// packet, so that small lag is left alone instead of being filled with silence (which would click).
/// Returns false when the recording must end: the writer is gone, or `stop` was set.
fn write_silence(
    a_tx: &std::sync::mpsc::SyncSender<(u32, SendWrap<IMFSample>)>,
    stop: &AtomicBool,
    audio_stream: u32,
    samples_written: &mut u64,
    audio_start: Instant,
    rate: u32,
    block_align: u16,
    threshold: i64,
    age: i64,
) -> bool {
    let elapsed_100ns = (audio_start.elapsed().as_nanos() / 100) as i64 - age;
    let expected = (elapsed_100ns * rate as i64) / 10_000_000;
    let mut missing = expected - *samples_written as i64;
    if missing <= threshold {
        return true;
    }
    let most = SLEPT.as_secs() as i64 * rate as i64;
    if missing > most {
        // The PC slept, or only the sound device was stuck. The video thread knows which: it ends the
        // recording after a sleep.
        std::thread::sleep(Duration::from_millis(100));
    }
    while missing > 0 {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let part = missing.min(most);
        let silent = vec![0u8; part as usize * block_align as usize];
        let pts = (*samples_written as i64) * 10_000_000 / rate as i64;
        let dur = (part * 10_000_000) / rate as i64;
        if let Ok(sample) = make_sample(&silent, pts, dur) {
            if a_tx.send((audio_stream, SendWrap(sample))).is_err() {
                return false;
            }
        }
        *samples_written += part as u64;
        missing -= part;
    }
    true
}

/// The audio thread: capture the default device's mix, fill silence when nothing is playing, and
/// when the device is lost - either `next_packet_size` or `grab` can fail - write silence and
/// rebuild the default device about once a second. No `device` at the start is a lost one from the
/// first moment: the gap starts at 0.0 s. Returns the gaps it saw: a lost device is a gap, not an
/// error, so the recording still ends with exit code 0. Extracted so the tests drive the real loop
/// with a fake device.
fn run_audio_thread(
    mut device: Option<SoundDeviceBox>,
    rebuild: Box<dyn Fn() -> Result<SoundDeviceBox> + Send>,
    retry_after: Duration,
    default_check: Duration,
    audio_stream: u32,
    a_tx: std::sync::mpsc::SyncSender<(u32, SendWrap<IMFSample>)>,
    a_stop: Arc<AtomicBool>,
    rate: u32,
    block_align: u16,
) -> Vec<SoundGap> {
    com_init_mt();
    let mut samples_written: u64 = 0;
    // The length of the last packet the device handed over, in frames. It is the silence threshold:
    // the small lag between two packets is left alone, not filled with silence.
    let mut last_packet: i64 = 0;
    let audio_start = Instant::now();
    let mut gaps: Vec<SoundGap> = Vec::new();
    let secs = || audio_start.elapsed().as_secs_f64();
    // While there is no device: since when, and why.
    let mut open = (device.is_none() && !a_stop.load(Ordering::Relaxed)).then(|| (secs(), device_reason(&AUDCLNT_E_DEVICE_INVALIDATED.into())));
    let mut last_retry = Instant::now();
    let mut last_default_check = Instant::now();

    while !a_stop.load(Ordering::Relaxed) {
        let Some(current) = &mut device else {
            // Keep the track continuous with silence and retry the default device.
            if !write_silence(&a_tx, &a_stop, audio_stream, &mut samples_written, audio_start, rate, block_align, last_packet, 0) {
                break;
            }
            if last_retry.elapsed() >= retry_after {
                last_retry = Instant::now();
                if let Ok(new_device) = rebuild() {
                    device = Some(new_device);
                    gaps.extend(open.take().map(|(start_secs, reason)| SoundGap { start_secs, end_secs: secs(), reason }));
                }
            }
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };

        // Follow the default device: about twice a second, ask Windows whether this device is still
        // the default. If it moved, open the new default first, then stop the old one; a change is
        // normal, so it adds no gap. If the new device can't open, or Windows can't name the default,
        // keep the old one and ask again at the next check.
        if last_default_check.elapsed() >= default_check {
            last_default_check = Instant::now();
            if let Ok(false) = current.still_default() {
                if let Ok(new_device) = rebuild() {
                    current.stop();
                    *current = new_device;
                }
            }
        }

        let packet = match current.next_packet_size() {
            Ok(0) => Ok(None),
            Ok(_) => current.grab().map(Some),
            Err(e) => Err(e),
        };
        match packet {
            Ok(Some((bytes, frames, age))) => {
                current.release(frames);
                // Silence up to the moment this packet was captured, not up to now. Packets wait in
                // the device's buffer during a stall; that wait is the packet's age, not missing
                // time, so writing silence up to now would put it in the track twice.
                if !write_silence(&a_tx, &a_stop, audio_stream, &mut samples_written, audio_start, rate, block_align, last_packet, age) {
                    break;
                }
                let pts = (samples_written as i64) * 10_000_000 / rate as i64;
                let dur = (frames as i64 * 10_000_000) / rate as i64;
                if let Ok(sample) = make_sample(&bytes, pts, dur) {
                    if a_tx.send((audio_stream, SendWrap(sample))).is_err() {
                        break;
                    }
                }
                samples_written += frames as u64;
                last_packet = frames as i64;
            }
            Ok(None) => {
                // Nothing is playing: fill silence so the track stays continuous.
                if !write_silence(&a_tx, &a_stop, audio_stream, &mut samples_written, audio_start, rate, block_align, last_packet, 0) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                // Either call failed: the device is gone.
                current.stop();
                last_retry = Instant::now();
                open = Some((secs(), device_reason(&e)));
                device = None;
            }
        }
    }

    // However the loop ended: the other threads wind down too.
    a_stop.store(true, Ordering::Relaxed);
    if let Some(current) = &mut device {
        current.stop();
    }
    gaps.extend(open.map(|(start_secs, reason)| SoundGap { start_secs, end_secs: secs(), reason }));
    gaps
}

/// The encoder's limits, measured over 34 sizes: at most 36864 blocks of 16x16 pixels
/// (`ceil(w/16) * ceil(h/16)`); at most 8192 pixels per side; at least 146x50 once rounded down to
/// even. The encoder takes 145x49 raw, but an odd side rounds down past that, so 146x50 is the
/// smallest size that works.
const MAX_BLOCKS: u64 = 36864;
const MAX_SIDE: u32 = 8192;
/// The longest normal recording.
pub(crate) const MAX_SECONDS: u64 = 300;

/// How long a recording runs when `asked` for this many seconds, or for none.
pub(crate) fn length(asked: Option<u64>) -> u64 {
    asked.unwrap_or(MAX_SECONDS).min(MAX_SECONDS)
}

/// What to try, best first: the longest side, the 16x16 blocks, and whether the graphics card encodes.
/// Not every card takes the largest sizes. The last one is Windows' own encoder on the processor.
const TRIES: [(u32, u64, bool); 4] =
    [(MAX_SIDE, MAX_BLOCKS, true), (4096, MAX_BLOCKS, true), (1920, 8160, true), (1920, 8160, false)];
const MIN_W: u32 = 146;
const MIN_H: u32 = 50;

/// The 16x16 blocks a w x h picture needs.
fn blocks(w: u32, h: u32) -> u64 {
    (w as u64).div_ceil(16) * (h as u64).div_ceil(16)
}

/// The file's size for a window of w x h. A window that fits: its size rounded down to even, exactly
/// as before. Too large: scaled down with its proportions kept to the largest size that fits all the
/// limits, both sides even. Too small: an error naming the window and the minimum. Pure, so a test
/// can drive every limit without a window.
fn file_size(w: u32, h: u32) -> std::result::Result<(u32, u32), String> {
    fit(w, h, MAX_SIDE, MAX_BLOCKS)
}

/// The first of `TRIES` whose encoder `open` can make, with the file's size. An encoder refuses when it
/// is made, before any picture, so the next one can still take over. If all refuse, the first error.
fn first_encoder<T>(w: u32, h: u32, mut open: impl FnMut(u32, u32, bool) -> Result<T>) -> Result<(T, u32, u32)> {
    let mut first_err = None;
    let mut last = None;
    for (side, most, card) in TRIES {
        // A window that is too small once scaled down cannot use this one.
        let Ok((fw, fh)) = fit(w, h, side, most) else { continue };
        if last.replace((fw, fh, card)) == Some((fw, fh, card)) {
            continue; // The same again.
        }
        match open(fw, fh, card) {
            Ok(t) => return Ok((t, fw, fh)),
            Err(e) => {
                println!("the {} refused {fw}x{fh}: {e}", if card { "graphics card's encoder" } else { "processor's encoder" });
                first_err.get_or_insert(e);
            }
        }
    }
    Err(first_err.unwrap_or_else(|| windows::Win32::Foundation::E_INVALIDARG.into()))
}

/// `file_size` for any limits.
fn fit(w: u32, h: u32, max_side: u32, max_blocks: u64) -> std::result::Result<(u32, u32), String> {
    let even = |v: u32| v & !1;
    // Only the upper limits: the search below scales a window down, and a scaled picture can fall
    // under the minimum. If the minimum were part of "fits", the search would read that as "still too
    // large" and keep halving, down to 0x0. The minimum is checked on the result instead.
    let fits_upper = |fw: u32, fh: u32| {
        fw <= max_side && fh <= max_side && blocks(fw, fh) <= max_blocks
    };
    let scaled = |by: f64| (even((w as f64 * by) as u32), even((h as f64 * by) as u32));
    let (mut fw, mut fh) = (even(w), even(h));
    if !fits_upper(fw, fh) {
        // Too large: the largest size, proportions kept, that fits the upper limits. Bisect the scale
        // factor; a smaller scale only ever shrinks the picture, so "fits" is monotonic in it.
        let mut lo = 0.0f64;
        let mut hi = 1.0f64;
        for _ in 0..64 {
            let mid = (lo + hi) / 2.0;
            let (mw, mh) = scaled(mid);
            if fits_upper(mw, mh) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        (fw, fh) = scaled(lo);
    }
    // A window scaled to fit the upper limits can still be too small, e.g. a very wide short one.
    if fw < MIN_W || fh < MIN_H {
        return Err(format!(
            "the window is too small to record: {}x{}, it needs at least {}x{}",
            w, h, MIN_W, MIN_H
        ));
    }
    Ok((fw, fh))
}

impl Recorder {
    pub fn new(hwnd: HWND, path: &str, with_audio: bool, fps: u32) -> Result<Recorder> {
        let gpu = crate::d3d::create_gpu()?;
        let source = CaptureSource::for_window(hwnd, &gpu.device)?;
        let (w, h) = (source.width, source.height);
        // H.264 needs even dimensions, and the encoder has size limits; file_size is the one home of
        // both. A window too small to record is refused here, before any file is made.
        file_size(w, h)
            .map_err(|m| windows::core::Error::new(windows::Win32::Foundation::E_INVALIDARG, m))?;

        let (graph, enc_w, enc_h) = first_encoder(w, h, |fw, fh, card| Graph::new(path, fw, fh, fps, with_audio, &gpu.device, card))?;
        // A missing sound device at the start is not a reason to refuse the recording: the piece
        // begins without sound, and the audio loop keeps trying until a device appears.
        let loopback = if with_audio { Loopback::new().ok() } else { None };
        // Start the capture last, once the encoder is built: the first picture is then fresh, and
        // the film does not jump back by the time `Graph::new` took.
        source.start()?;

        Ok(Recorder {
            gpu,
            source,
            graph,
            loopback,
            stop: Arc::new(AtomicBool::new(false)),
            enc_w,
            enc_h,
        })
    }

    pub fn stop_handle(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }

    /// Run the recording to completion (blocks). Call `stop_handle` from elsewhere to finish.
    /// Returns the sound gaps the recording saw; empty means the sound never dropped out.
    /// `first_pic`, when given, receives `PieceReport::Recording` once the first picture has
    /// reached the file - the clip loop waits for it before it stops the previous piece.
    pub fn run(&mut self, first_pic: Option<std::sync::mpsc::SyncSender<PieceReport>>) -> Result<Vec<SoundGap>> {
        // The grabber owns the capture pieces. A window handle is not `Send`, so it travels wrapped.
        let frame_pool = self.source.frame_pool.clone();
        let context = self.gpu.context.clone();
        let device = self.gpu.device.clone();
        let hwnd = SendWrap(self.source.hwnd);
        let enc_w = self.enc_w;
        let enc_h = self.enc_h;
        let g_stop = self.stop.clone();
        run_recording(
            move |ftx| {
                run_grabber_thread(
                    frame_pool,
                    context,
                    device,
                    ftx,
                    enc_w,
                    enc_h,
                    hwnd.into_inner(),
                    g_stop,
                )
            },
            enc_w,
            enc_h,
            self.graph.sink_writer.clone(),
            self.graph.video_stream,
            self.graph.audio_stream,
            self.graph.fps,
            self.loopback.take(),
            self.stop.clone(),
            first_pic,
        )
    }
}

/// The whole recording: the grabber, video, audio and writer threads, wound down by `stop`. This
/// is `Recorder::run`'s body, kept as its own function so a test can drive it without a window: a
/// free-threaded capture pool and an already-closed hwnd need no WGC, yet run the real threads.
fn run_recording(
    grab: impl FnOnce(std::sync::mpsc::SyncSender<SendWrap<ID3D11Texture2D>>) -> Option<windows::core::Error> + Send + 'static,
    enc_w: u32,
    enc_h: u32,
    sink_writer: IMFSinkWriter,
    video_stream: u32,
    audio_stream: Option<u32>,
    fps: u32,
    loopback: Option<Loopback>,
    stop: Arc<AtomicBool>,
    first_pic: Option<std::sync::mpsc::SyncSender<PieceReport>>,
) -> Result<Vec<SoundGap>> {
    let frame_dur = 10_000_000 / fps as i64;
    let sink_writer = SendWrap(sink_writer);

    // Bounded so the encoder's samples can't pile up without limit.
    let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, SendWrap<IMFSample>)>(4);
    // Grabber -> encoder frame pipe: whole textures, bounded so only a few are in flight.
    let (ftx, frx) = std::sync::mpsc::sync_channel::<SendWrap<ID3D11Texture2D>>(2);

    // --- frame grabber: pushes newest BGRA frames, then ends ---
    let grabber_handle = std::thread::spawn(move || grab(ftx));

    // --- video encoder: paced on a clock for a steady frame rate ---
    let v_stop = stop.clone();
    let v_tx = tx.clone();
    let video_handle = std::thread::spawn(move || {
        run_video_thread(frx, v_tx, video_stream, fps, frame_dur, enc_w, enc_h, v_stop)
    });

    // --- audio thread: loopback capture, silence-filled to stay continuous ---
    let a_stop = stop.clone();
    // It runs whenever audio was asked for, even with no device yet: it then starts "lost", so
    // the gap begins at 0.0 s and the rebuild keeps trying until a device appears. The format is
    // fixed (48 kHz, 16-bit, stereo), so it does not depend on a device existing.
    let audio_handle = audio_stream.map(|audio_stream| {
        let device = loopback.map(|lb| Box::new(lb) as SoundDeviceBox);
        // When the device is lost or missing, rebuild it from whatever the default endpoint is then.
        let rebuild: Box<dyn Fn() -> Result<SoundDeviceBox> + Send> =
            Box::new(|| Loopback::new().map(|lb| Box::new(lb) as SoundDeviceBox));
        // The audio sender is made only with sound. The writer waits for every sender to be gone
        // before it finalizes; with no sound no thread would take this sender, so one made here
        // would keep the writer - and so `run` - waiting for ever.
        let a_tx = tx.clone();
        std::thread::spawn(move || {
            run_audio_thread(
                device,
                rebuild,
                Duration::from_secs(1),
                Duration::from_millis(500),
                audio_stream,
                a_tx,
                a_stop,
                Loopback::RATE,
                Loopback::BLOCK_ALIGN,
            )
        })
    });

    // --- writer thread: mux samples into the MP4, surfacing the first error ---
    let writer_handle = std::thread::spawn(move || {
        run_writer_thread(rx, sink_writer, video_stream, first_pic)
    });

    drop(tx); // let rx close once the producer threads finish
    let grabber_err = grabber_handle.join().ok().flatten();
    let video_err = video_handle.join().ok().flatten();
    let writer_err = writer_handle.join().ok().flatten();
    // The audio thread no longer fails the recording: a lost device is a gap, reported below.
    let audio_gaps = audio_handle.and_then(|h| h.join().ok()).unwrap_or_default();

    // The producer errors come first: when a producer fails it sets the stop flag, the
    // others wind down, and a Finalize failure afterwards is only a consequence, so it
    // must not hide the error that actually ended the recording.
    if let Some(e) = grabber_err.or(video_err).or(writer_err) {
        return Err(e);
    }
    Ok(audio_gaps)
}

/// Scales a window's picture into the fixed-size file with the GPU's video processor: the
/// window region is read with `SetStreamSourceRect`, placed in the letterboxed rectangle with
/// `SetStreamDestRect`, and the area around it is painted black with `SetOutputBackgroundColor`.
/// The input and output colour spaces are both pinned to full-range RGB, so a BGRA8 frame is
/// resampled, not converted. Rebuilt whenever the surface size changes, because the processor is
/// created for one input size.
struct VideoScaler {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
}

impl VideoScaler {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        in_w: u32,
        in_h: u32,
        out_w: u32,
        out_h: u32,
    ) -> Result<VideoScaler> {
        unsafe {
            let video_device: ID3D11VideoDevice = device.cast()?;
            let video_context: ID3D11VideoContext1 = context.cast()?;
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: 30, Denominator: 1 },
                InputWidth: in_w,
                InputHeight: in_h,
                OutputFrameRate: DXGI_RATIONAL { Numerator: 30, Denominator: 1 },
                OutputWidth: out_w,
                OutputHeight: out_h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = video_device.CreateVideoProcessorEnumerator(&desc)?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;
            // Full-range RGB on both ends: the frame is resampled, not colour-converted.
            let cs = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
            video_context.VideoProcessorSetStreamColorSpace1(&processor, 0, cs);
            video_context.VideoProcessorSetOutputColorSpace1(&processor, cs);
            // Black around the picture.
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 },
                },
            };
            video_context.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            Ok(VideoScaler {
                video_device,
                video_context,
                enumerator,
                processor,
                in_w,
                in_h,
                out_w,
                out_h,
            })
        }
    }

    /// Read the `src_w x src_h` top-left region of `surface` and draw it, scaled to fit, into a
    /// new `out_w x out_h` texture at (dst_left, dst_top) with size (dst_w, dst_h); the rest is
    /// black. Returns the texture for the encoder.
    fn blit(
        &self,
        device: &ID3D11Device,
        surface: &ID3D11Texture2D,
        src_w: u32,
        src_h: u32,
        dst_left: u32,
        dst_top: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<ID3D11Texture2D> {
        unsafe {
            // The output texture, a render target so the processor can draw into it.
            let tex = create_texture(device, &D3D11_TEXTURE2D_DESC {
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..bgra_desc(self.out_w, self.out_h)
            })?;
            // The processor renders into the texture through an output view made from it.
            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
            self.video_device
                .CreateVideoProcessorOutputView(&tex, &self.enumerator, &out_desc, Some(&mut out_view))?;
            let out_view = out_view.unwrap();
            // An input view on the frame's surface.
            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
            self.video_device
                .CreateVideoProcessorInputView(surface, &self.enumerator, &in_desc, Some(&mut in_view))?;
            let in_view = in_view.unwrap();
            // Which part of the surface to read, and where it lands in the file.
            let src_rect = RECT { left: 0, top: 0, right: src_w as i32, bottom: src_h as i32 };
            let dst_rect = RECT {
                left: dst_left as i32,
                top: dst_top as i32,
                right: (dst_left + dst_w) as i32,
                bottom: (dst_top + dst_h) as i32,
            };
            self.video_context
                .VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&src_rect));
            self.video_context
                .VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&dst_rect));
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: BOOL(1),
                pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
                ..Default::default()
            };
            // The array owns the stream, so the input view can be taken back out after the blt.
            let mut streams = [stream];
            let blt = self
                .video_context
                .VideoProcessorBlt(&self.processor, &out_view, 0, &streams);
            // The input view lives in a ManuallyDrop, so nothing releases it: take it back out
            // and drop it whether the blt succeeded or failed. A view keeps its surface alive,
            // and the surface is as large as all the screens.
            drop(std::mem::ManuallyDrop::take(&mut streams[0].pInputSurface));
            blt?;
            Ok(tex)
        }
    }
}

/// A captured frame as a new texture of the file's size, or `None` when the frame is to be skipped.
fn file_picture(
    frame: &Direct3D11CaptureFrame,
    context: &ID3D11DeviceContext,
    device: &ID3D11Device,
    scaler: &mut Option<VideoScaler>,
    enc_w: u32,
    enc_h: u32,
) -> Result<Option<ID3D11Texture2D>> {
    let Ok(size) = frame.ContentSize() else { return Ok(None) };
    let (cw, ch) = (size.Width as u32, size.Height as u32);
    // The surface this frame holds, and its real size. The pool is never resized,
    // so the surface is the pool's fixed (virtual screen) size.
    let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
    let src: ID3D11Texture2D = unsafe { access.GetInterface() }?;
    let mut surf = D3D11_TEXTURE2D_DESC::default();
    unsafe { src.GetDesc(&mut surf) };
    // A surface smaller than the content is an incomplete frame: the window just
    // changed size and the pool has not caught up. A whole frame always follows,
    // so skip this one rather than send a cut-off picture.
    if surf.Width < cw || surf.Height < ch {
        return Ok(None);
    }
    // Copy 1:1 when the window, rounded down to even, is exactly the file's size - the
    // plain pixel-for-pixel case. The window may have been scaled to this file size, so this
    // is not "its first size" - it is "the size the file was built for".
    if (cw & !1) == enc_w && (ch & !1) == enc_h {
        return frame_to_texture(context, device, &src, enc_w, enc_h).map(Some);
    }
    // Anything else (a window scaled to a smaller file, or one that changed size): fit it into
    // the file, centred, with black borders, using the video processor. The scaler matches the
    // surface it blits; rebuild it when that changes.
    if scaler.as_ref().is_none_or(|s| s.in_w != surf.Width || s.in_h != surf.Height) {
        *scaler = Some(VideoScaler::new(device, context, surf.Width, surf.Height, enc_w, enc_h)?);
    }
    let (l, t, dw, dh) = letterbox_rect(cw, ch, enc_w, enc_h);
    // Read only the part of the surface the window covers: past the
    // content size a shrunk window leaves undefined data.
    scaler.as_ref().unwrap().blit(device, &src, cw, ch, l, t, dw, dh).map(Some)
}

/// The frame grabber thread: take the newest frame from the capture pool, copy it into a new
/// texture, and hand it to the video thread. If the recorded window is gone that is a normal
/// end - set the stop flag and return no error, so the file is saved. Returns the first real error.
fn run_grabber_thread(
    frame_pool: Direct3D11CaptureFramePool,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    ftx: std::sync::mpsc::SyncSender<SendWrap<ID3D11Texture2D>>,
    enc_w: u32,
    enc_h: u32,
    hwnd: HWND,
    stop: Arc<AtomicBool>,
) -> Option<windows::core::Error> {
    com_init_mt();
    // The capture pool is created at the virtual screen size and never resized, so its
    // surface is always at least as large as the window. The scaler is built for that
    // surface and rebuilt only if the surface size ever changes.
    let mut scaler: Option<VideoScaler> = None;
    let err = loop {
        if stop.load(Ordering::Relaxed) {
            break None;
        }
        // If the recorded window is gone, that is a normal end, not an error: wind the
        // others down and return no error, so the file is saved and the exit is 0.
        if unsafe { IsWindow(Some(hwnd)) }.0 == 0 {
            break None;
        }
        match frame_pool.TryGetNextFrame() {
            // The frame stays alive until its copy is handed over.
            Ok(frame) => match file_picture(&frame, &context, &device, &mut scaler, enc_w, enc_h) {
                Ok(Some(tex)) => {
                    if ftx.send(SendWrap(tex)).is_err() {
                        break None; // The video thread is gone.
                    }
                }
                Ok(None) => {} // Not a whole frame; one always follows.
                Err(e) => break Some(e),
            },
            Err(_) => {
                // No frame waiting; give the stop flag a chance to be seen.
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    };
    // However the loop ended: tell the other threads to wind down, so `run` does not keep waiting.
    stop.store(true, Ordering::Relaxed);
    err
}

/// The video encoder thread: each tick, drain the newest texture (repeating the last when the
/// grabber is idle), wrap it in a sample, and push it to the writer. Returns the first error -
/// a texture that will not become a sample is reported, not skipped, so run() can say why the
/// file stopped early.
fn run_video_thread(
    frx: std::sync::mpsc::Receiver<SendWrap<ID3D11Texture2D>>,
    v_tx: std::sync::mpsc::SyncSender<(u32, SendWrap<IMFSample>)>,
    video_stream: u32,
    fps: u32,
    frame_dur: i64,
    enc_w: u32,
    enc_h: u32,
    stop: Arc<AtomicBool>,
) -> Option<windows::core::Error> {
    let interval = Duration::from_secs_f64(1.0 / fps as f64);
    // The video thread keeps the last texture, so a tick without a new frame can
    // still repeat the picture. Nobody writes to it after the grabber copied it.
    let mut last: Option<ID3D11Texture2D> = None;
    let mut frame_number: u64 = 0;
    let mut next_tick = Instant::now();
    let mut last_tick = next_tick;
    let err = loop {
        if stop.load(Ordering::Relaxed) {
            break None;
        }
        // Pace on the clock so a static window still yields a steady rate.
        let now = Instant::now();
        if now - last_tick > SLEPT {
            break None;
        }
        last_tick = now;
        if now < next_tick {
            std::thread::sleep(next_tick - now);
        }
        // An encoder that is too slow, or a stall: leave pictures out instead of falling further behind.
        let behind = now.saturating_duration_since(next_tick);
        if behind > BEHIND && last.is_some() {
            let skipped = (behind.as_secs_f64() * fps as f64) as u32;
            frame_number += skipped as u64;
            next_tick += interval * skipped;
        }
        next_tick += interval;
        // Take the newest waiting texture; if there is none, repeat the last.
        if let Some(newest) = frx.try_iter().last() {
            last = Some(newest.into_inner());
        }
        let Some(tex) = &last else { continue }; // nothing captured yet
        let pts = (frame_number as i64) * 10_000_000 / fps as i64;
        let frame_bytes = enc_w * enc_h * 4;
        match make_texture_sample(tex, frame_bytes, pts, frame_dur) {
            Ok(sample) => {
                if v_tx.send((video_stream, SendWrap(sample))).is_err() {
                    break None; // The writer is gone.
                }
            }
            // A failed sample build is a real error, not a skipped frame.
            Err(e) => break Some(e),
        }
        frame_number += 1;
    };
    // However the loop ended: let the grabber and audio wind down too.
    stop.store(true, Ordering::Relaxed);
    err
}

/// The writer thread: mux each sample the producers send into the MP4. Returns the first error -
/// a write that fails ends the loop, but Finalize still runs so the file keeps everything written
/// before the failure. A Finalize error only counts if nothing earlier already failed.
fn run_writer_thread(
    rx: std::sync::mpsc::Receiver<(u32, SendWrap<IMFSample>)>,
    sink_writer: SendWrap<IMFSinkWriter>,
    video_stream: u32,
    mut first_pic: Option<std::sync::mpsc::SyncSender<PieceReport>>,
) -> Option<windows::core::Error> {
    com_init_mt();
    let sink_writer = sink_writer.into_inner();
    let mut first_err: Option<windows::core::Error> = None;
    for (stream, sample) in rx.iter() {
        let sample = sample.into_inner();
        // The time of the first picture, taken just before it is written, so the piece's file can be
        // named after it rather than after the moment the recorder was built.
        let report = if stream == video_stream { first_pic.take() } else { None };
        let written_at = SystemTime::now();
        if let Err(e) = unsafe { sink_writer.WriteSample(stream, &sample) } {
            first_err = Some(e);
            break;
        }
        // The first picture that reaches the file. The clip loop waits for this report before it
        // stops the previous piece, so a piece only counts as recording once it has really written.
        if let Some(tx) = report {
            let _ = tx.send(PieceReport::Recording(written_at));
        }
    }
    // Finalize even after a failed WriteSample, so the file keeps everything that
    // was written before the failure.
    if let Err(e) = unsafe { sink_writer.Finalize() } {
        if first_err.is_none() {
            first_err = Some(e);
        }
    }
    first_err
}

/// The rectangle, in pixels, where a window of `win_w x win_h` lands when it is fitted -
/// proportions kept, centred - into a file of `file_w x file_h`; the area around it is black.
/// Returns (left, top, width, height). Integer maths, so there is no rounding drift: whichever
/// dimension is the tighter fit exactly fills the file, and the other is scaled by the same
/// factor and floored, so the rectangle always stays inside the file.
fn letterbox_rect(win_w: u32, win_h: u32, file_w: u32, file_h: u32) -> (u32, u32, u32, u32) {
    if win_w == 0 || win_h == 0 || file_w == 0 || file_h == 0 {
        return (0, 0, file_w, file_h);
    }
    // scale_w = file_w / win_w and scale_h = file_h / win_h; the smaller is the fit. Width is
    // the tighter fit when scale_w <= scale_h, i.e. file_w * win_h <= file_h * win_w.
    let (dst_w, dst_h) = if file_w as u64 * win_h as u64 <= file_h as u64 * win_w as u64 {
        (file_w, (win_h as u64 * file_w as u64 / win_w as u64) as u32)
    } else {
        ((win_w as u64 * file_h as u64 / win_h as u64) as u32, file_h)
    };
    let left = (file_w - dst_w) / 2;
    let top = (file_h - dst_h) / 2;
    (left, top, dst_w, dst_h)
}

/// Copy the top-left `enc_w` x `enc_h` region of a WGC frame into a new texture of
/// exactly that size (the encoder's even-sized crop). The frame is dropped by the caller
/// once the copy is handed over, so the capture pool never runs short; the new texture belongs
/// to the encoder's sample and lives until that sample is released.
fn frame_to_texture(
    context: &ID3D11DeviceContext,
    device: &ID3D11Device,
    src: &ID3D11Texture2D,
    enc_w: u32,
    enc_h: u32,
) -> Result<ID3D11Texture2D> {
    unsafe {
        let tex = create_texture(device, &bgra_desc(enc_w, enc_h))?;
        // An explicit box of enc_w x enc_h: with an odd window the frame is a pixel larger
        // than the texture, and a None box would leave the edge cut to the driver.
        let src_box = D3D11_BOX { right: enc_w, bottom: enc_h, back: 1, ..Default::default() };
        context.CopySubresourceRegion(&tex, 0, 0, 0, 0, src, 0, Some(&src_box));
        Ok(tex)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::d3d::tests::{bgra_texture, texture_of};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_D24_UNORM_S8_UINT, DXGI_SAMPLE_DESC};


    #[test]
    fn the_file_size_fits_the_encoders_limits() {
        // Sizes measured to work: the file is the window rounded down to even, as before.
        for (w, h) in [
            (4096, 2304),
            (3072, 3072),
            (5202, 1808),
            (8192, 1100),
            (1000, 8192),
            (146, 50),
            (200, 50),
        ] {
            assert_eq!(
                file_size(w, h).unwrap(),
                (w & !1, h & !1),
                "{}x{} should fit as-is",
                w, h
            );
        }
        // Sizes one step past a limit: scaled down to the largest size that fits all limits.
        // 8194x60 and 8200x98 are wide and short, so scaling them down nearly to the side limit
        // leaves the height barely over the minimum - the case that used to collapse to 0x0.
        for (w, h) in [
            (4096, 2306),
            (3074, 3072),
            (5202, 1810),
            (8194, 1000),
            (8194, 60),
            (8200, 98),
        ] {
            let (fw, fh) = file_size(w, h).unwrap();
            assert!(fw <= 8192 && fh <= 8192, "{}x{} -> {}x{} side over", w, h, fw, fh);
            assert!(fw >= 146 && fh >= 50, "{}x{} -> {}x{} under min", w, h, fw, fh);
            assert!(
                blocks(fw, fh) <= MAX_BLOCKS,
                "{}x{} -> {}x{} blocks over",
                w, h, fw, fh
            );
            assert!(fw <= w && fh <= h, "{}x{} -> {}x{} grew", w, h, fw, fh);
            // One check that catches both a collapsed result (0x0) and one wrongly shrunk to the
            // minimum: a scale-down keeps proportions, so no side may fall below half the window's.
            assert!(
                fw * 2 >= w && fh * 2 >= h,
                "{}x{} -> {}x{} collapsed or wrong proportions",
                w, h, fw, fh
            );
        }
        // Too small: an error naming the window and the minimum.
        assert_eq!(
            file_size(130, 130).unwrap_err(),
            "the window is too small to record: 130x130, it needs at least 146x50"
        );
        assert_eq!(
            file_size(144, 200).unwrap_err(),
            "the window is too small to record: 144x200, it needs at least 146x50"
        );
        assert_eq!(
            file_size(200, 48).unwrap_err(),
            "the window is too small to record: 200x48, it needs at least 146x50"
        );
        // Just over the minimum works; an odd size rounds down to even.
        assert_eq!(file_size(146, 50).unwrap(), (146, 50));
        assert_eq!(file_size(147, 51).unwrap(), (146, 50));
        // Wide and short: the side limit binds, and the height lands just over the minimum.
        assert_eq!(file_size(8194, 60).unwrap(), (8192, 58));
        assert_eq!(file_size(8200, 98).unwrap(), (8192, 96));
    }

    /// A depth-stencil texture is one MFCreateDXGISurfaceBuffer rejects, so it makes
    /// make_texture_sample fail for real - no window or capture needed.
    fn depth_texture() -> ID3D11Texture2D {
        let gpu = crate::d3d::create_gpu().unwrap();
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: 4,
                Height: 4,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_D24_UNORM_S8_UINT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: 0,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let px = [0u8; 4 * 4 * 4];
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: px.as_ptr() as *const _,
                SysMemPitch: 16,
                SysMemSlicePitch: 0,
            };
            let mut t: Option<ID3D11Texture2D> = None;
            gpu.device
                .CreateTexture2D(&desc, Some(&init), Some(&mut t))
                .unwrap();
            t.unwrap()
        }
    }

    #[test]
    fn letterbox_fits_a_wider_window() {
        // A 21:9 window in a 16:9 file: full width, black bars top and bottom.
        assert_eq!(letterbox_rect(2560, 1080, 1280, 720), (0, 90, 1280, 540));
    }

    #[test]
    fn letterbox_fits_a_taller_window() {
        // A square window in a 16:9 file: full height, black bars left and right.
        assert_eq!(letterbox_rect(1000, 1000, 1280, 720), (280, 0, 720, 720));
    }

    #[test]
    fn letterbox_an_equal_window_fills_the_file() {
        // Same proportions: no borders, so the picture is pixel for pixel.
        assert_eq!(letterbox_rect(1280, 720, 1280, 720), (0, 0, 1280, 720));
        assert_eq!(letterbox_rect(800, 600, 800, 600), (0, 0, 800, 600));
    }

    #[test]
    fn letterbox_a_tiny_window_is_scaled_up_and_centred() {
        // A tiny window keeps its proportions and is centred, scaled up to fit.
        assert_eq!(letterbox_rect(10, 10, 1280, 720), (280, 0, 720, 720));
    }

    #[test]
    fn letterbox_handles_odd_sizes_without_drift() {
        // Odd sizes: integer maths keeps the rectangle inside the file, no rounding drift.
        assert_eq!(letterbox_rect(1001, 1001, 800, 600), (100, 0, 600, 600));
        assert_eq!(letterbox_rect(1001, 501, 800, 600), (0, 100, 800, 400));
        // A one-pixel window still fits and stays centred.
        let (l, t, w, h) = letterbox_rect(1, 1, 640, 480);
        assert_eq!((w, h), (480, 480));
        assert_eq!((l, t), (80, 0));
    }

    /// The video processor really scales and letterboxes: a 16:9 grey frame into a 4:3 file
    /// comes out centred with black bars, and the middle keeps the picture's colour.
    #[test]
    fn the_video_processor_scales_and_letterboxes_a_frame() {
        let gpu = crate::d3d::create_gpu().unwrap();
        let source = bgra_texture(&gpu, 640, 360);
        let scaler = VideoScaler::new(&gpu.device, &gpu.context, 640, 360, 320, 240).unwrap();
        // 640x360 into 320x240: the width fits, the height is 180, centred with 30-pixel bars.
        assert_eq!(letterbox_rect(640, 360, 320, 240), (0, 30, 320, 180));
        let out = scaler
            .blit(&gpu.device, &source, 640, 360, 0, 30, 320, 180)
            .unwrap();
        // Read the file back through a staging texture.
        let staging = crate::d3d::create_staging(&gpu.device, 320, 240).unwrap();
        unsafe {
            use windows::Win32::Graphics::Direct3D11::{
                D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
            };
            gpu.context.CopyResource(&staging, &out);
            let mut mapped = std::mem::zeroed::<D3D11_MAPPED_SUBRESOURCE>();
            gpu.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let px =
                std::slice::from_raw_parts(mapped.pData as *const u8, (320 * 240 * 4) as usize);
            let pitch = mapped.RowPitch as usize;
            let bar = &px[5 * pitch + 160 * 4..][..4]; // inside the top black bar
            let middle = &px[120 * pitch + 160 * 4..][..4]; // inside the picture
            assert_eq!((bar[0], bar[1], bar[2]), (0, 0, 0), "the bar should be black");
            assert!(
                middle[2] > 20,
                "the middle should hold the grey source, got {}",
                middle[2]
            );
            gpu.context.Unmap(&staging, 0);
        }
    }

    #[test]
    fn the_video_thread_reports_a_failed_sample() {
        // The mechanism: a depth texture will not become a sample.
        let tex = depth_texture();
        assert!(
            make_texture_sample(&tex, 64, 0, 333_333).is_err(),
            "a depth-stencil texture must fail the surface-buffer wrap"
        );

        // The propagation: run_video_thread returns that error instead of skipping it.
        let (ftx, frx) = std::sync::mpsc::sync_channel::<SendWrap<ID3D11Texture2D>>(2);
        let (tx, _rx) = std::sync::mpsc::sync_channel::<(u32, SendWrap<IMFSample>)>(4);
        ftx.send(SendWrap(tex)).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_watcher = stop.clone();
        let err = run_video_thread(frx, tx, 0, 30, 333_333, 4, 4, stop);
        assert!(
            err.is_some(),
            "the failed sample build must reach the caller, not be skipped"
        );
        assert!(
            stop_watcher.load(Ordering::Relaxed),
            "the video thread must set the stop flag so the other threads wind down"
        );
    }

    #[test]
    fn a_recording_is_at_most_five_minutes() {
        assert_eq!([None, Some(30), Some(300), Some(301), Some(u64::MAX)].map(length), [300, 30, 300, 300, 300]);
    }

    #[test]
    fn a_refused_encoder_gives_way_to_the_next() {
        // Refuse the first `n` and see what is asked for.
        let asked = |w, h, n: usize| {
            let mut seen = Vec::new();
            let r = first_encoder(w, h, |fw, fh, card| {
                seen.push((fw, fh, card));
                if seen.len() > n { Ok(()) } else { Err(windows::core::Error::new(windows::core::HRESULT(-(seen.len() as i32)), "no")) }
            });
            (seen, r.map(|(_, fw, fh)| (fw, fh)))
        };
        assert_eq!(asked(2560, 1440, 0), (vec![(2560, 1440, true)], Ok((2560, 1440))));
        let all = vec![(2560, 1440, true), (1920, 1080, true), (1920, 1080, false)];
        assert_eq!(asked(2560, 1440, 2), (all.clone(), Ok((1920, 1080))));
        let (seen, r) = asked(2560, 1440, 9);
        assert_eq!((seen, r.unwrap_err().code().0), (all, -1), "all refused: the first error");
        assert_eq!(asked(1280, 720, 1).0, [(1280, 720, true), (1280, 720, false)]);
        // Too small once scaled down to 1920: only the larger ones are asked.
        assert_eq!(asked(8000, 60, 9).0, [(8000, 60, true)]);
    }

    #[test]
    fn a_real_refusal_leaves_the_file_free_for_the_next_encoder() {
        let gpu = crate::d3d::create_gpu().unwrap();
        let path = std::env::temp_dir().join("dub-test-second-encoder.mp4");
        let p = path.to_str().unwrap();
        // No encoder takes a picture this wide; if one ever does, this test says so.
        assert!(Graph::new(p, 16000, 64, 30, false, &gpu.device, true).is_err());
        let g = Graph::new(p, 320, 240, 30, false, &gpu.device, false).unwrap();
        let sample = crate::mf::make_texture_sample(&bgra_texture(&gpu, 320, 240), 320 * 240 * 4, 0, 333_333).unwrap();
        unsafe { g.sink_writer.WriteSample(g.video_stream, &sample) }.unwrap();
        unsafe { g.sink_writer.Finalize() }.unwrap();
        assert!(crate::clip::is_finished(&path));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_processors_encoder_makes_a_finished_file() {
        let gpu = crate::d3d::create_gpu().unwrap();
        let path = std::env::temp_dir().join("dub-test-processor-encoder.mp4");
        let g = Graph::new(path.to_str().unwrap(), 1920, 1080, 30, false, &gpu.device, false).unwrap();
        for i in 0..10 {
            let sample = crate::mf::make_texture_sample(&bgra_texture(&gpu, 1920, 1080), 1920 * 1080 * 4, i * 333_333, 333_333).unwrap();
            unsafe { g.sink_writer.WriteSample(g.video_stream, &sample) }.unwrap();
        }
        unsafe { g.sink_writer.Finalize() }.unwrap();
        assert!(crate::clip::is_finished(&path));
        let _ = std::fs::remove_file(&path);
    }

    /// Without a window: 30 good frames, then a write that really fails, and the file is
    /// still finished with the error reported. The failing write is a sample on a stream the
    /// writer does not have, which makes WriteSample return an error for real.
    #[test]
    fn thirty_good_frames_then_a_failed_write_finishes_the_file() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/e5-failed-write.mp4");
        let _ = std::fs::remove_file(&path);
        let gpu = crate::d3d::create_gpu().unwrap();
        let graph =
            Graph::new(path.to_str().unwrap(), 320, 240, 30, false, &gpu.device, true)
                .expect("sink writer must build");
        let tex = bgra_texture(&gpu, 320, 240);

        // Big enough to hold every sample before the writer starts draining them.
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, SendWrap<IMFSample>)>(64);
        for i in 0..30u64 {
            let s = make_texture_sample(&tex, (320 * 240 * 4) as u32, i as i64 * 333_333, 333_333)
                .expect("texture sample must build");
            tx.send((graph.video_stream, SendWrap(s))).unwrap();
        }
        // The write that really fails: a stream number the writer does not have.
        let bad =
            make_texture_sample(&tex, (320 * 240 * 4) as u32, 30 * 333_333 + 1, 333_333).unwrap();
        tx.send((99, SendWrap(bad))).unwrap();
        drop(tx);

        let err = run_writer_thread(
            rx,
            SendWrap(graph.sink_writer.clone()),
            graph.video_stream,
            None,
        );
        assert!(
            err.is_some(),
            "the failed write must reach the caller, not be skipped"
        );
        assert!(
            crate::clip::is_finished(&path),
            "Finalize must still run so the file holds the 30 good frames"
        );
        let size = std::fs::metadata(&path).unwrap().len();
        assert!(
            size > 1000,
            "file should hold the frames written before the failure, got {size}"
        );
    }

    /// Without a window: when the recorded window is gone the grabber ends normally - no
    /// error, and it sets the stop flag so the other threads wind down. A null HWND is the same
    /// IsWindow answer a closed window gives, so this exercises the normal-end branch for real.
    #[test]
    fn a_gone_window_ends_the_grabber_normally() {
        use windows::core::Interface;
        use windows::Graphics::Capture::Direct3D11CaptureFramePool;
        use windows::Graphics::DirectX::DirectXPixelFormat;
        use windows::Win32::Graphics::Dxgi::IDXGIDevice;
        use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;

        let gpu = crate::d3d::create_gpu().unwrap();
        // A free-threaded capture pool needs only a device, no window.
        let direct3d_device = unsafe {
            let dxgi_device: IDXGIDevice = gpu.device.cast().unwrap();
            let winrt_device: windows::core::IInspectable =
                CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device).unwrap();
            winrt_device
                .cast::<windows::Graphics::DirectX::Direct3D11::IDirect3DDevice>()
                .unwrap()
        };
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &direct3d_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            windows::Graphics::SizeInt32 { Width: 320, Height: 240 },
        )
        .unwrap();
        let (ftx, _frx) = std::sync::mpsc::sync_channel::<SendWrap<ID3D11Texture2D>>(2);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_watcher = stop.clone();

        // HWND null: IsWindow reports it gone, the same answer a closed window gives.
        let err = run_grabber_thread(
            frame_pool,
            gpu.context.clone(),
            gpu.device.clone(),
            ftx,
            320,
            240,
            HWND(std::ptr::null_mut()),
            stop,
        );
        assert!(
            err.is_none(),
            "a gone window is a normal end, not an error, so the file is saved"
        );
        assert!(
            stop_watcher.load(Ordering::Relaxed),
            "the grabber must set the stop flag so the other threads wind down"
        );
    }

    // --- A recording without sound must end, and leave a playable file ---

    #[test]
    fn a_recording_without_sound_ends_and_is_playable() {
        // `record --no-audio` used to never end. run_recording made the audio sender even with
        // no sound, and with no thread to take it the sender lived past `drop(tx)`, so the writer
        // waited for every sender to be gone for ever and `run` waited for the writer. The sender is
        // now made only with sound. run_recording is driven here with a stand-in grabber that pushes a
        // few real textures, so no WGC and no window are needed, yet the real video, writer and join
        // logic still runs. With the old order the recording never returned and the file had no moov.
        let gpu = crate::d3d::create_gpu().unwrap();
        let dir = std::env::temp_dir().join("dub_noaudio_test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("noaudio.mp4");
        let _ = std::fs::remove_file(&path);
        let path_str = path.to_str().unwrap().to_string();

        let graph = crate::mf::Graph::new(&path_str, 320, 240, 30, false, &gpu.device, true).unwrap();
        // The thread owns the COM pieces, so they travel as SendWrap.
        let sink_writer = SendWrap(graph.sink_writer.clone());
        let video_stream = graph.video_stream;
        let audio_stream = graph.audio_stream;
        let fps = graph.fps;
        let stop = Arc::new(AtomicBool::new(false));

        // A stand-in grabber: a few real BGRA textures, then it ends like a window that closed. The
        // video thread only sees the textures on the channel, so no capture is involved.
        let textures: Vec<_> = (0..5).map(|_| SendWrap(bgra_texture(&gpu, 320, 240))).collect();
        let stop_for_grab = stop.clone();
        let grab = move |ftx: std::sync::mpsc::SyncSender<SendWrap<ID3D11Texture2D>>| -> Option<windows::core::Error> {
            for tex in textures {
                let _ = ftx.send(tex);
            }
            // Like the real grabber, signal the end so the video and writer threads wind down.
            stop_for_grab.store(true, Ordering::Relaxed);
            None
        };

        // Run the real wiring with no sound. With the old order it never returned; bound it so a
        // regression fails the test instead of hanging it.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = run_recording(
                grab,
                320,
                240,
                sink_writer.into_inner(),
                video_stream,
                audio_stream,
                fps,
                None,
                stop,
                None,
            );
            let _ = done_tx.send(r.is_ok());
        });
        let ended = done_rx.recv_timeout(std::time::Duration::from_secs(15));
        assert!(
            ended.is_ok(),
            "a recording without sound never ended: the writer waited for an audio sender no thread held"
        );
        assert!(
            ended.unwrap(),
            "the no-sound recording ended with an error, not a finished file"
        );
        assert!(
            crate::clip::is_finished(&path),
            "the file must end with a complete moov box, or no player will open it"
        );
    }

    // --- A sound device that fails, comes back, or never comes back ---

    fn fake_err(msg: &str) -> windows::core::Error {
        windows::core::Error::new(windows::core::HRESULT(0x8000_0001u32 as i32), msg)
    }

    fn start_mf() {
        use windows::Win32::Media::MediaFoundation::{MFStartup, MF_VERSION};
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| { unsafe { MFStartup(MF_VERSION, 0) }.ok(); });
    }

    /// A stand-in sound device. `packets` scripts `next_packet_size` (popped per call; once empty
    /// it reports 0 packets, i.e. nothing is playing). `buffers` scripts `grab` the same way.
    #[derive(Default)]
    struct FakeDevice {
        packets: std::collections::VecDeque<Result<u32>>,
        buffers: std::collections::VecDeque<Result<(Vec<u8>, u32, i64)>>,
        /// Scripts `still_default`, popped per check; once empty it reports `Ok(true)` (still the
        /// default), so a device that says nothing stays where it is.
        default_checks: std::collections::VecDeque<Result<bool>>,
    }

    impl FakeDevice {
        /// Fails on the first poll, as an unplugged headset does.
        fn fails_next_packet_size() -> Self {
            FakeDevice {
                packets: vec![Err(fake_err("the sound device is gone"))].into(),
                ..Default::default()
            }
        }
        /// Reports packets but fails when one is read.
        fn fails_get_buffer() -> Self {
            FakeDevice {
                packets: vec![Ok(480)].into(),
                buffers: vec![Err(fake_err("the buffer could not be read"))].into(),
                ..Default::default()
            }
        }
        /// A working device: reports a packet and hands back one real buffer, then goes quiet.
        fn working() -> Self {
            FakeDevice::working_with(0x40, vec![])
        }
        /// A working device that fills its buffers with one byte, so a test can tell which device the
        /// sound came from. `default_checks` scripts `still_default` for the follow-the-default tests.
        fn working_with(byte: u8, default_checks: Vec<Result<bool>>) -> Self {
            FakeDevice {
                packets: vec![Ok(480)].into(),
                buffers: vec![Ok((vec![byte; 480 * 4], 480, 0))].into(),
                default_checks: default_checks.into(),
            }
        }
        /// A device that is fine but silent: reports 0 packets forever.
        fn silent() -> Self {
            FakeDevice::default()
        }
        /// A working device whose packets arrive a little late, the way a steady tone keeps coming:
        /// real sound, then a short quiet breath before the next packet. The deficit between packets
        /// stays around one packet and no further.
        fn working_late() -> Self {
            let buf = || Ok((vec![0x40u8; 480 * 4], 480, 0));
            // A couple of quiet polls first, so the track is already a little behind when the first
            // packet lands, then one real packet per ~10 ms with a breath between.
            let mut packets: Vec<Result<u32>> = vec![Ok(0), Ok(0)];
            let mut buffers: Vec<Result<(Vec<u8>, u32, i64)>> = Vec::new();
            for _ in 0..100 {
                packets.push(Ok(480));
                buffers.push(buf());
                packets.push(Ok(0));
                packets.push(Ok(0));
            }
            FakeDevice { packets: packets.into(), buffers: buffers.into(), ..Default::default() }
        }
    }

    impl SoundDevice for FakeDevice {
        fn next_packet_size(&mut self) -> Result<u32> {
            self.packets.pop_front().unwrap_or(Ok(0))
        }
        fn grab(&mut self) -> Result<(Vec<u8>, u32, i64)> {
            self.buffers.pop_front().unwrap_or_else(|| Ok((vec![0u8; 480 * 4], 480, 0)))
        }
        fn release(&mut self, _frames: u32) {}
        fn stop(&mut self) {}
        fn still_default(&mut self) -> Result<bool> {
            self.default_checks.pop_front().unwrap_or(Ok(true))
        }
    }

    /// Run the real audio loop with fake devices for `duration`, then stop it. Returns the gaps and
    /// the samples the thread handed to the writer as (PCM bytes, presentation time in 100 ns units),
    /// so a test can tell real sound from the silence written during a gap. The retry interval is
    /// 20 ms so the rebuild happens quickly instead of waiting the real second.
    fn run_audio_test(
        initial: FakeDevice,
        rebuilds: Vec<FakeDevice>,
        duration: Duration,
    ) -> (Vec<SoundGap>, Vec<(Vec<u8>, i64)>) {
        start_mf();
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, SendWrap<IMFSample>)>(256);
        let stop = Arc::new(AtomicBool::new(false));
        let queue: std::collections::VecDeque<SoundDeviceBox> =
            rebuilds.into_iter().map(|d| Box::new(d) as SoundDeviceBox).collect();
        let q = Arc::new(std::sync::Mutex::new(queue));
        let q2 = q.clone();
        let rebuild: Box<dyn Fn() -> Result<SoundDeviceBox> + Send> = Box::new(move || {
            q2.lock().unwrap().pop_front().ok_or_else(|| fake_err("no devices left"))
        });
        let stop2 = stop.clone();
        let handle = std::thread::spawn(move || {
            run_audio_thread(
                Some(Box::new(initial)),
                rebuild,
                Duration::from_millis(20),
                Duration::from_millis(20),
                0,
                tx,
                stop2,
                48000,
                4,
            )
        });
        std::thread::sleep(duration);
        stop.store(true, Ordering::Relaxed);
        let gaps = handle.join().unwrap();
        let samples: Vec<(Vec<u8>, i64)> = rx
            .iter()
            .map(|(_stream, sample)| {
                let sample = sample.into_inner();
                let pts = unsafe { sample.GetSampleTime().unwrap_or(0) };
                (sample_pcm(&sample), pts)
            })
            .collect();
        (gaps, samples)
    }

    /// The PCM bytes of one sample the audio thread produced.
    fn sample_pcm(sample: &IMFSample) -> Vec<u8> {
        unsafe {
            let buf = sample.ConvertToContiguousBuffer().unwrap();
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None).unwrap();
            let len = buf.GetCurrentLength().unwrap() as usize;
            let bytes = std::slice::from_raw_parts(ptr as *const u8, len).to_vec();
            buf.Unlock().unwrap();
            bytes
        }
    }

    #[test]
    fn a_failed_get_next_packet_size_is_a_gap_not_an_error() {
        // The device fails on the first poll; the rebuild brings a working one back.
        let (gaps, _samples) = run_audio_test(
            FakeDevice::fails_next_packet_size(),
            vec![FakeDevice::working()],
            Duration::from_millis(120),
        );
        assert_eq!(gaps.len(), 1, "one loss must be exactly one gap");
        assert!(gaps[0].end_secs > gaps[0].start_secs, "the gap must close when the device returns");
        assert!(gaps[0].reason.contains("gone"), "the gap must say why: {}", gaps[0].reason);
    }

    #[test]
    fn a_failed_get_buffer_is_a_gap_too() {
        // Packets are available, but reading the buffer fails: same recovery as above.
        let (gaps, _samples) = run_audio_test(
            FakeDevice::fails_get_buffer(),
            vec![FakeDevice::working()],
            Duration::from_millis(120),
        );
        assert_eq!(gaps.len(), 1, "a failed GetBuffer must be one gap, not the end of the recording");
        assert!(gaps[0].end_secs > gaps[0].start_secs);
    }

    #[test]
    fn a_device_that_comes_back_records_again() {
        // After the rebuild the new device really hands over samples again.
        let (gaps, samples) = run_audio_test(
            FakeDevice::fails_next_packet_size(),
            vec![FakeDevice::working()],
            Duration::from_millis(150),
        );
        assert_eq!(gaps.len(), 1);
        // The silence written during the gap is a sample too, so look for the working device's real
        // 0x40 bytes rather than just "some sample arrived", and check the time they were given.
        let real: Vec<&(Vec<u8>, i64)> = samples
            .iter()
            .filter(|(bytes, _)| bytes.first() == Some(&0x40))
            .collect();
        assert!(!real.is_empty(), "the sound must come back after the device returns");
        assert!(
            real[0].1 > 0,
            "the real sound is placed after the silence that filled the gap, not at 0.0 s"
        );
    }

    #[test]
    fn a_steady_tone_is_not_cut_by_silence_between_packets() {
        // A working device delivers its sound in packets, and between two packets the track is a
        // little behind the clock with nothing missing. That small lag must not be filled with
        // silence - that is what clicked before. Only the very start may be silent.
        let (_gaps, samples) =
            run_audio_test(FakeDevice::working_late(), vec![], Duration::from_millis(120));
        let real = samples.iter().filter(|(b, _)| b.first() == Some(&0x40)).count();
        let silence = samples.len() - real;
        assert!(real > 5, "the steady tone must be recorded, got {} samples", real);
        assert!(
            silence <= 3,
            "the tone was cut by {} silence samples between packets",
            silence
        );
    }

    #[test]
    fn a_packet_that_waited_gets_no_silence_before_it() {
        start_mf();
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, SendWrap<IMFSample>)>(16);
        // The track started a second ago and is 100 ms behind: 43 200 of the 48 000 frames written.
        let start = Instant::now() - Duration::from_secs(1);
        let mut written: u64 = 43_200;
        // A packet that waited 100 ms in the device's buffer is 100 ms old. Silence is written up to
        // the packet's capture time, so the track is exactly where it should be: no silence, no sample.
        assert!(write_silence(&tx, &AtomicBool::new(false), 0, &mut written, start, 48000, 4, 480, 1_000_000));
        assert_eq!(written, 43_200, "a waited packet must not add silence before it");
        assert!(rx.try_recv().is_err(), "no sample may be sent for the waited packet");
        // A fresh packet (age 0): the track is a full second behind, so 4 800 frames of silence are
        // written to catch up - exactly one sample.
        assert!(write_silence(&tx, &AtomicBool::new(false), 0, &mut written, start, 48000, 4, 480, 0));
        assert!(written >= 48_000, "the track must catch up to now, wrote {}", written);
        let (_stream, _sample) = rx.try_recv().expect("exactly one silence sample");
        assert!(rx.try_recv().is_err(), "only one sample is sent");
    }

    #[test]
    fn a_sleep_ends_the_recording_and_is_not_filled() {
        start_mf();
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, SendWrap<IMFSample>)>(16);
        let mut written: u64 = 0;
        // A stall of some seconds is filled.
        let start = Instant::now() - Duration::from_millis(5_500);
        assert!(write_silence(&tx, &AtomicBool::new(false), 0, &mut written, start, 48000, 4, 480, 0));
        assert!((264_000..300_000).contains(&written), "wrote {written}");
        assert_eq!(rx.try_iter().count(), 1);
        // After a sleep the video thread sets `stop`, and nothing more is written.
        let start = Instant::now() - Duration::from_secs(36);
        let stop = AtomicBool::new(true);
        assert!(!write_silence(&tx, &stop, 0, &mut written, start, 48000, 4, 480, 0));
        assert_eq!(rx.try_iter().count(), 0);
        // Only the sound was stuck: the picture went on, so the recording does too.
        stop.store(false, Ordering::Relaxed);
        assert!(write_silence(&tx, &stop, 0, &mut written, start, 48000, 4, 480, 0));
        assert!((36 * 48_000..37 * 48_000).contains(&written), "wrote {written}");
        assert!(rx.try_iter().count() > 1);
    }

    #[test]
    fn a_slow_encoder_leaves_pictures_out_and_stays_on_the_clock() {
        let gpu = crate::d3d::create_gpu().unwrap();
        let (ftx, frx) = std::sync::mpsc::sync_channel::<SendWrap<ID3D11Texture2D>>(2);
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, SendWrap<IMFSample>)>(4);
        ftx.send(SendWrap(bgra_texture(&gpu, 320, 240))).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let video_stop = stop.clone();
        let start = Instant::now();
        let video = std::thread::spawn(move || run_video_thread(frx, tx, 0, 30, 333_333, 320, 240, video_stop).is_none());
        // Ten pictures a second get through where thirty come in.
        let (mut last, mut worst) = (-1, 0.0f64);
        while start.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(100));
            let (_, sample) = rx.recv().unwrap();
            let pts = unsafe { sample.into_inner().GetSampleTime() }.unwrap();
            assert!(pts > last, "the time goes forward");
            last = pts;
            worst = worst.max(start.elapsed().as_secs_f64() - pts as f64 / 1e7);
        }
        stop.store(true, Ordering::Relaxed);
        drop(rx);
        assert!(video.join().unwrap());
        assert!(worst < 1.5, "the picture was {worst} s behind");
    }

    #[test]
    fn a_device_that_never_comes_back_leaves_one_open_gap() {
        // Every rebuild fails, so the gap stays open until the recording ends.
        let (gaps, _samples) = run_audio_test(
            FakeDevice::fails_next_packet_size(),
            vec![],
            Duration::from_millis(120),
        );
        assert_eq!(gaps.len(), 1, "a device that never returns is still one gap");
        assert!(gaps[0].end_secs > 0.05, "the open gap is closed at the end of the recording");
    }

    #[test]
    fn silence_without_a_failure_is_not_a_gap() {
        // A device that is fine but silent: no gap, just silence.
        let (gaps, _samples) = run_audio_test(FakeDevice::silent(), vec![], Duration::from_millis(120));
        assert!(gaps.is_empty(), "nothing playing is not a device failure");
    }

    #[test]
    fn two_losses_are_two_gaps() {
        // The cable drops, comes back, drops again: two gaps, not one long span.
        let (gaps, _samples) = run_audio_test(
            FakeDevice::fails_next_packet_size(),
            vec![FakeDevice::fails_next_packet_size(), FakeDevice::working()],
            Duration::from_millis(200),
        );
        assert_eq!(gaps.len(), 2, "each loss must be named separately");
        assert!(
            gaps[1].start_secs >= gaps[0].end_secs,
            "the second gap starts after the first closes"
        );
    }

    #[test]
    fn format_gaps_names_each_loss_and_summarises_many() {
        assert_eq!(format_gaps(&[]), "");
        let one = vec![SoundGap { start_secs: 10.0, end_secs: 12.5, reason: "gone".into() }];
        assert_eq!(format_gaps(&one), "sound missing from 10.0s to 12.5s (gone)");
        // Two losses: both named, so it is clear where they were.
        let two = vec![
            SoundGap { start_secs: 1.0, end_secs: 2.0, reason: "gone".into() },
            SoundGap { start_secs: 300.0, end_secs: 305.0, reason: "gone".into() },
        ];
        assert_eq!(
            format_gaps(&two),
            "sound missing from 1.0s to 2.0s (gone); from 300.0s to 305.0s (gone)"
        );
        // Many: the first five named, then the count and total of the rest.
        let seven: Vec<SoundGap> = (0..7)
            .map(|i| SoundGap {
                start_secs: i as f64 * 10.0,
                end_secs: i as f64 * 10.0 + 1.0,
                reason: "gone".into(),
            })
            .collect();
        assert_eq!(
            format_gaps(&seven),
            "sound missing from 0.0s to 1.0s (gone); from 10.0s to 11.0s (gone); from 20.0s to 21.0s (gone); from 30.0s to 31.0s (gone); from 40.0s to 41.0s (gone); and 2 more, 7.0s in total"
        );
    }

    // The default device changes during a recording. The old device fills its buffers with
    // 0x40 and the new one with 0x80, so the bytes say which device the sound came from.

    #[test]
    fn a_moved_default_device_is_followed() {
        // The default moves while recording. The old device says it is no longer the default, the
        // rebuild opens the new one, and from then the sound comes from it. A change is normal: no gap.
        let (gaps, samples) = run_audio_test(
            FakeDevice::working_with(0x40, vec![Ok(false)]),
            vec![FakeDevice::working_with(0x80, vec![])],
            Duration::from_millis(150),
        );
        assert!(gaps.is_empty(), "a change of device is normal, not a gap");
        let new_sound = samples.iter().filter(|(b, _)| b.first() == Some(&0x80)).count();
        assert!(new_sound > 0, "the sound must come from the new default device");
    }

    #[test]
    fn a_new_default_that_cannot_open_leaves_the_old_one_running() {
        // The default moves, but the rebuild fails (no device left to open), so the old one goes on and
        // the loop tries again at the next check. The old device's 0x40 sound keeps coming, no gap.
        let (gaps, samples) = run_audio_test(
            FakeDevice::working_with(0x40, vec![Ok(false), Ok(false), Ok(false)]),
            vec![],
            Duration::from_millis(150),
        );
        assert!(gaps.is_empty(), "a device that cannot be replaced is not a gap while the old one works");
        let old_sound = samples.iter().filter(|(b, _)| b.first() == Some(&0x40)).count();
        assert!(old_sound > 0, "the old device must keep recording");
    }

    #[test]
    fn a_default_that_cannot_be_named_leaves_the_old_one_running() {
        // Windows cannot say what the default device is right now (still_default is an Err), so the
        // loop keeps the old device. That is not a loss, so there is no gap.
        let (gaps, samples) = run_audio_test(
            FakeDevice::working_with(
                0x40,
                vec![Err(fake_err("no default device")), Err(fake_err("no default device"))],
            ),
            vec![],
            Duration::from_millis(150),
        );
        assert!(gaps.is_empty(), "not being able to name the default is not a device failure");
        let old_sound = samples.iter().filter(|(b, _)| b.first() == Some(&0x40)).count();
        assert!(old_sound > 0, "the old device must keep recording while the default cannot be named");
    }

    #[test]
    fn a_default_that_stays_is_not_reopened() {
        // The default does not move, so nothing is reopened: the rebuild device (0x80) is never used and
        // all the sound is the old device's (0x40). No silence is added for a change that never happened.
        let (gaps, samples) = run_audio_test(
            FakeDevice::working_with(0x40, vec![Ok(true), Ok(true), Ok(true)]),
            vec![FakeDevice::working_with(0x80, vec![])],
            Duration::from_millis(150),
        );
        assert!(gaps.is_empty());
        let new_sound = samples.iter().filter(|(b, _)| b.first() == Some(&0x80)).count();
        assert_eq!(new_sound, 0, "the default never moved, so the new device must not be opened");
        let old_sound = samples.iter().filter(|(b, _)| b.first() == Some(&0x40)).count();
        assert!(old_sound > 0, "the old device keeps recording");
    }

    // --- Written before this file was condensed: sound times, the start without a sound device, the
    // first-picture report, the plain copy, graphics memory, and a writer that is gone ---

    /// Wait until `ready`, for 10 s at most. Says whether it came true.
    fn wait_for(ready: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        while !ready() {
            if start.elapsed() > Duration::from_secs(10) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// Run `f` on a thread of its own, so a loop that never ends fails the test instead of hanging it.
    fn ends_in_time<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(15)).unwrap_or_else(|e| panic!("{what} did not end: {e}"))
    }

    /// The real audio loop with a fake device, and one more device to come back with. It never asks
    /// for the default device within a test.
    fn audio_loop(
        device: impl SoundDevice + Send + 'static,
        next: Option<FakeDevice>,
        tx: std::sync::mpsc::SyncSender<(u32, SendWrap<IMFSample>)>,
        stop: Arc<AtomicBool>,
    ) {
        let next = std::sync::Mutex::new(next);
        let rebuild: Box<dyn Fn() -> Result<SoundDeviceBox> + Send> = Box::new(move || {
            let device = next.lock().unwrap().take();
            device.map(|d| Box::new(d) as SoundDeviceBox).ok_or_else(|| fake_err("no devices left"))
        });
        run_audio_thread(
            Some(Box::new(device)),
            rebuild,
            Duration::from_millis(20),
            Duration::from_secs(3600),
            0,
            tx,
            stop,
            48000,
            4,
        );
    }

    /// One sample as the writer gets it.
    struct Heard {
        bytes: Vec<u8>,
        time: i64,
        length: i64,
    }

    impl Heard {
        fn new(sample: SendWrap<IMFSample>) -> Self {
            let sample = sample.into_inner();
            Heard {
                bytes: sample_pcm(&sample),
                time: unsafe { sample.GetSampleTime() }.unwrap(),
                length: unsafe { sample.GetSampleDuration() }.unwrap(),
            }
        }
        /// Sound from a fake device, not silence.
        fn is_real(&self) -> bool {
            self.bytes[0] == 0x40
        }
        /// 16-bit stereo: four bytes a frame.
        fn frames(&self) -> i64 {
            self.bytes.len() as i64 / 4
        }
    }

    /// Run the audio loop until `done` is content with what the writer got, and give all of it back.
    fn audio_until(
        device: impl SoundDevice + Send + 'static,
        next: Option<FakeDevice>,
        done: impl Fn(&[Heard]) -> bool,
    ) -> Vec<Heard> {
        start_mf();
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, SendWrap<IMFSample>)>(256);
        let stop = Arc::new(AtomicBool::new(false));
        let loop_stop = stop.clone();
        let handle = std::thread::spawn(move || audio_loop(device, next, tx, loop_stop));
        let start = Instant::now();
        let mut heard: Vec<Heard> = Vec::new();
        while !done(&heard) {
            assert!(start.elapsed() < Duration::from_secs(10), "the expected sound never came");
            let (_stream, sample) =
                rx.recv_timeout(Duration::from_secs(10)).expect("the audio loop must go on sending");
            heard.push(Heard::new(sample));
        }
        stop.store(true, Ordering::Relaxed);
        // Until the loop has ended and let go of its sender.
        heard.extend(rx.iter().map(|(_stream, sample)| Heard::new(sample)));
        handle.join().unwrap();
        heard
    }

    /// Every sample starts exactly where the ones before it end: no hole, no overlap.
    fn assert_no_holes(heard: &[Heard]) {
        let mut before = 0i64;
        for (i, h) in heard.iter().enumerate() {
            assert_eq!(h.time, before * 10_000_000 / 48_000, "sample {i} is not where the sound before it ends");
            assert_eq!(h.length, h.frames() * 10_000_000 / 48_000, "sample {i} has the wrong length");
            before += h.frames();
        }
    }

    /// A device whose first answer comes late, as after a stall, with one packet of the given age.
    struct StalledDevice {
        age: i64,
        asked: bool,
    }

    impl SoundDevice for StalledDevice {
        fn next_packet_size(&mut self) -> Result<u32> {
            if self.asked {
                return Ok(0);
            }
            self.asked = true;
            // The stall itself, not a wait for something.
            std::thread::sleep(Duration::from_millis(50));
            Ok(480)
        }
        fn grab(&mut self) -> Result<(Vec<u8>, u32, i64)> {
            Ok((vec![0x40u8; 480 * 4], 480, self.age))
        }
        fn release(&mut self, _frames: u32) {}
        fn stop(&mut self) {}
        fn still_default(&mut self) -> Result<bool> {
            Ok(true)
        }
    }

    #[test]
    fn silence_and_sound_follow_each_other_without_a_hole() {
        // Lost at first (silence), then three packets of uneven lengths, then quiet (silence again).
        let packet = |frames: u32| -> Result<(Vec<u8>, u32, i64)> {
            Ok((vec![0x40u8; frames as usize * 4], frames, 0))
        };
        let back = FakeDevice {
            packets: vec![Ok(0), Ok(480), Ok(0), Ok(441), Ok(7)].into(),
            buffers: vec![packet(480), packet(441), packet(7)].into(),
            ..Default::default()
        };
        let heard = audio_until(FakeDevice::fails_next_packet_size(), Some(back), |heard| {
            heard.iter().filter(|h| h.is_real()).count() == 3 && !heard[heard.len() - 1].is_real()
        });
        assert!(!heard[0].is_real(), "the time without a device is silence");
        assert_no_holes(&heard);
    }

    #[test]
    fn the_loop_uses_the_packets_age_after_a_stall() {
        // The loop itself. The packet is older than the recording, so all of the stall is the
        // packet's waiting time and none of it is missing sound: the packet comes first, at 0.
        let old = audio_until(StalledDevice { age: 100_000_000, asked: false }, None, |heard| {
            heard.iter().any(Heard::is_real)
        });
        assert!(old[0].is_real(), "silence was written for time the packet had only waited");
        assert_eq!(old[0].time, 0);
        assert_no_holes(&old);

        // A fresh packet after the same stall: the 50 ms really had no sound, so silence comes first.
        let fresh = audio_until(StalledDevice { age: 0, asked: false }, None, |heard| {
            heard.iter().any(Heard::is_real)
        });
        let silent: i64 = fresh.iter().take_while(|h| !h.is_real()).map(Heard::frames).sum();
        assert!(silent >= 2_400, "50 ms are 2400 frames, got {silent}");
        assert_no_holes(&fresh);
    }

    #[test]
    fn a_stop_before_the_first_look_is_no_missing_sound() {
        let (tx, _rx) = std::sync::mpsc::sync_channel::<(u32, SendWrap<IMFSample>)>(4);
        let gaps = run_audio_thread(
            None,
            Box::new(|| Err(fake_err("no devices left"))),
            Duration::from_millis(20),
            Duration::from_secs(3600),
            0,
            tx,
            Arc::new(AtomicBool::new(true)),
            48000,
            4,
        );
        assert!(gaps.is_empty());
    }

    #[test]
    fn a_writer_that_is_gone_ends_the_audio_loop() {
        start_mf();
        fn check(what: &str, device: impl SoundDevice + Send + 'static) {
            let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, SendWrap<IMFSample>)>(4);
            drop(rx);
            let stop = Arc::new(AtomicBool::new(false));
            let loop_stop = stop.clone();
            ends_in_time(what, move || audio_loop(device, None, tx, loop_stop));
            assert!(stop.load(Ordering::Relaxed), "{what}: the other threads must wind down too");
        }
        // Silence while nothing plays, silence without a device, and a packet.
        check("the quiet loop", FakeDevice::silent());
        check("the loop without a device", FakeDevice::fails_next_packet_size());
        check("the loop with a packet", StalledDevice { age: 100_000_000, asked: false });
    }

    #[test]
    fn a_writer_that_is_gone_ends_the_video_thread() {
        start_mf();
        let gpu = crate::d3d::create_gpu().unwrap();
        let (ftx, frx) = std::sync::mpsc::sync_channel::<SendWrap<ID3D11Texture2D>>(2);
        ftx.send(SendWrap(bgra_texture(&gpu, 320, 240))).unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, SendWrap<IMFSample>)>(4);
        drop(rx);
        let stop = Arc::new(AtomicBool::new(false));
        let video_stop = stop.clone();
        let err = ends_in_time("the video thread", move || {
            run_video_thread(frx, tx, 0, 30, 333_333, 320, 240, video_stop)
        });
        assert!(err.is_none(), "the writer reports its own error, the video thread has none: {err:?}");
        assert!(stop.load(Ordering::Relaxed), "the grabber and the sound must wind down too");
    }

    /// A video file with a name of its own in the temp folder, so tests can run side by side.
    fn temp_video(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("dub-test-{name}-{}.mp4", std::process::id()))
    }

    /// How many samples of one stream the writer has taken.
    fn samples_taken(writer: &IMFSinkWriter, stream: u32) -> u64 {
        use windows::Win32::Media::MediaFoundation::MF_SINK_WRITER_STATISTICS;
        let mut s = MF_SINK_WRITER_STATISTICS {
            cb: std::mem::size_of::<MF_SINK_WRITER_STATISTICS>() as u32,
            ..Default::default()
        };
        unsafe { writer.GetStatistics(stream, &mut s) }.unwrap();
        s.qwNumSamplesReceived
    }

    #[test]
    fn a_recording_that_starts_without_a_sound_device_names_the_gap() {
        // No device at the start is a gap from 0.0 s, not an error. The loop first looks for a real
        // device after a second, and this normally ends before that. On a very busy PC it may look,
        // which closes the gap and changes nothing that is checked here.
        let gpu = crate::d3d::create_gpu().unwrap();
        let path = temp_video("no-sound-device");
        let graph = Graph::new(path.to_str().unwrap(), 320, 240, 30, true, &gpu.device, true).unwrap();
        let (video_stream, audio_stream, fps) = (graph.video_stream, graph.audio_stream, graph.fps);
        let stop = Arc::new(AtomicBool::new(false));

        // Instead of the grabber: one picture, which the video thread repeats, then wait until ten
        // pictures and some sound have reached the writer.
        let picture = SendWrap(bgra_texture(&gpu, 320, 240));
        let watched = SendWrap(graph.sink_writer.clone());
        let grab_stop = stop.clone();
        let grab = move |ftx: std::sync::mpsc::SyncSender<SendWrap<ID3D11Texture2D>>| -> Option<windows::core::Error> {
            let watched = watched.into_inner();
            let _ = ftx.send(picture);
            let both = wait_for(|| {
                samples_taken(&watched, video_stream) >= 10 && samples_taken(&watched, audio_stream.unwrap()) > 0
            });
            grab_stop.store(true, Ordering::Relaxed);
            if both { None } else { Some(fake_err("pictures or silence never reached the writer")) }
        };
        let writer = SendWrap(graph.sink_writer.clone());
        let gaps = ends_in_time("the recording without a sound device", move || {
            run_recording(grab, 320, 240, writer.into_inner(), video_stream, audio_stream, fps, None, stop, None)
        })
        .expect("a missing sound device must not fail the recording");

        assert_eq!(gaps.len(), 1);
        assert!(gaps[0].start_secs < 0.5, "the gap begins with the recording, not at {}", gaps[0].start_secs);
        assert!(gaps[0].end_secs > gaps[0].start_secs, "the gap is closed at the end");
        assert_eq!(gaps[0].reason, "the sound device was disconnected (0x88890004)");
        assert!(crate::clip::is_finished(&path));
        drop(graph);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn only_the_first_picture_is_reported() {
        let gpu = crate::d3d::create_gpu().unwrap();
        let path = temp_video("first-picture");
        let graph = Graph::new(path.to_str().unwrap(), 320, 240, 30, true, &gpu.device, true).unwrap();
        let (video, audio) = (graph.video_stream, graph.audio_stream.unwrap());
        let tex = bgra_texture(&gpu, 320, 240);
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, SendWrap<IMFSample>)>(16);
        // Room for a report per sample, so a wrong extra one is counted and does not block.
        let (report_tx, report_rx) = std::sync::mpsc::sync_channel::<PieceReport>(16);
        let writer = SendWrap(graph.sink_writer.clone());
        let handle = std::thread::spawn(move || run_writer_thread(rx, writer, video, Some(report_tx)));

        // Sound comes first and is written, but it is not a picture.
        let sound = make_sample(&[0u8; 480 * 4], 0, 100_000).unwrap();
        tx.send((audio, SendWrap(sound))).unwrap();
        assert!(wait_for(|| samples_taken(&graph.sink_writer, audio) == 1), "the sound was never written");
        let before = SystemTime::now();
        for i in 0..10 {
            let sample = make_texture_sample(&tex, 320 * 240 * 4, i * 333_333, 333_333).unwrap();
            tx.send((video, SendWrap(sample))).unwrap();
        }
        drop(tx);
        let err = handle.join().unwrap();
        let after = SystemTime::now();

        assert!(err.is_none(), "{err:?}");
        let reports: Vec<PieceReport> = report_rx.try_iter().collect();
        assert_eq!(reports.len(), 1, "ten pictures are one report: {reports:?}");
        match &reports[0] {
            PieceReport::Recording(t) => {
                assert!(*t >= before && *t <= after, "it carries the picture's time, not the sound's")
            }
            other => panic!("the writer only reports that it records, got {other:?}"),
        }
        drop(graph);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_picture_that_was_not_written_is_not_reported() {
        // The clip loop stops the previous piece on this report, so it must mean "in the file".
        let gpu = crate::d3d::create_gpu().unwrap();
        let path = temp_video("unwritten-picture");
        let graph = Graph::new(path.to_str().unwrap(), 320, 240, 30, false, &gpu.device, true).unwrap();
        let tex = bgra_texture(&gpu, 320, 240);
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, SendWrap<IMFSample>)>(16);
        // Ten that work, so the file can be finished. Then one on a stream the writer does not have,
        // and that stream is the one the thread is told is the picture.
        for i in 0..11 {
            let sample = make_texture_sample(&tex, 320 * 240 * 4, i * 333_333, 333_333).unwrap();
            tx.send((if i < 10 { graph.video_stream } else { 99 }, SendWrap(sample))).unwrap();
        }
        drop(tx);
        let (report_tx, report_rx) = std::sync::mpsc::sync_channel::<PieceReport>(16);
        let err = run_writer_thread(rx, SendWrap(graph.sink_writer.clone()), 99, Some(report_tx));
        assert!(err.is_some(), "the failed write must be reported as an error");
        assert_eq!(report_rx.try_iter().count(), 0, "a picture that failed is not a recording");
        drop(graph);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_plain_copy_takes_the_top_left_pixels_one_to_one() {
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
        let gpu = crate::d3d::create_gpu().unwrap();
        // Every pixel says where it is. The frame is larger than the file, as a capture's usually is.
        let (sw, sh, w, h) = (64u32, 48u32, 30u32, 22u32);
        let pixel = |x: u32, y: u32| [x as u8, y as u8, 0x77, 0xFF];
        let pixels: Vec<u8> = (0..sh).flat_map(|y| (0..sw).flat_map(move |x| pixel(x, y))).collect();
        let src = texture_of(&gpu, sw, sh, &pixels);
        let copy = frame_to_texture(&gpu.context, &gpu.device, &src, w, h).unwrap();
        let mut got = D3D11_TEXTURE2D_DESC::default();
        unsafe { copy.GetDesc(&mut got) };
        assert_eq!((got.Width, got.Height, got.Format), (w, h, DXGI_FORMAT_B8G8R8A8_UNORM));

        let staging = crate::d3d::create_staging(&gpu.device, w, h).unwrap();
        let bgra = crate::capture::read_bgra_region(&gpu.context, &copy, &staging, w, h).unwrap();
        let want: Vec<u8> = (0..h).flat_map(|y| (0..w).flat_map(move |x| pixel(x, y))).collect();
        assert!(bgra == want, "the copy is not the frame's top left corner, pixel for pixel");
    }

    /// The graphics memory this process uses on the device's card, in bytes.
    fn graphics_memory(gpu: &crate::d3d::Gpu) -> u64 {
        use windows::Win32::Graphics::Dxgi::{
            DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3, IDXGIDevice,
        };
        let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        unsafe {
            // What was let go of is only freed once the waiting commands are sent.
            gpu.context.Flush();
            let device: IDXGIDevice = gpu.device.cast().unwrap();
            let adapter: IDXGIAdapter3 = device.GetAdapter().unwrap().cast().unwrap();
            adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info).unwrap();
        }
        info.CurrentUsage
    }

    #[test]
    fn a_scaled_picture_does_not_keep_its_frame_in_graphics_memory() {
        // The scaler's input view keeps its frame alive if nobody releases it: once about 85 MB were
        // left behind for every resized piece. 60 frames of 8 MB are about 500 MB, and the limit is
        // half of that, because the other tests use graphics memory in the same process.
        const LIMIT: u64 = 250_000_000;
        let gpu = crate::d3d::create_gpu().unwrap();
        let scaler = VideoScaler::new(&gpu.device, &gpu.context, 1920, 1080, 320, 240).unwrap();
        let before = graphics_memory(&gpu);
        let frames: Vec<ID3D11Texture2D> = (0..60).map(|_| bgra_texture(&gpu, 1920, 1080)).collect();
        // Frames that are held do show. Without this the check below could pass by seeing nothing.
        assert!(
            wait_for(|| graphics_memory(&gpu) > before + LIMIT),
            "60 held frames do not show in the graphics memory, so this test cannot measure"
        );
        for frame in frames {
            scaler.blit(&gpu.device, &frame, 1920, 1080, 0, 30, 320, 180).unwrap();
        }
        // Freeing happens a little later, so wait for it. Frames that are kept never go away.
        assert!(
            wait_for(|| graphics_memory(&gpu) < before + LIMIT),
            "the scaled frames are still in graphics memory: {} MB more than before",
            graphics_memory(&gpu).saturating_sub(before) / 1_000_000
        );
    }

    #[test]
    fn format_gaps_names_five_and_counts_from_the_sixth() {
        let gaps: Vec<SoundGap> = (0..6)
            .map(|i| SoundGap { start_secs: i as f64 * 10.0, end_secs: i as f64 * 10.0 + 1.0, reason: "gone".into() })
            .collect();
        let five = "sound missing from 0.0s to 1.0s (gone); from 10.0s to 11.0s (gone); from 20.0s to 21.0s (gone); from 30.0s to 31.0s (gone); from 40.0s to 41.0s (gone)";
        assert_eq!(format_gaps(&gaps[..5]), five);
        assert_eq!(format_gaps(&gaps), format!("{five}; and 1 more, 6.0s in total"));
    }
}
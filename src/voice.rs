//! Voice: the commands there are, and the microphone's endless sound cut into sentences.
//! 16 kHz mono float samples in. What a sentence means is decided in `model.rs`.

use std::collections::VecDeque;
use std::path::Path;

use anyhow::{bail, Context};

/// What was said. The spoken words have their own meaning: "Dub, stop" while nothing
/// records must not start a recording. A button shows its present meaning; a spoken word has its own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Said {
    /// Record for this many seconds; None is "until I stop".
    Record(Option<u64>),
    /// "Dub, record" without a length: it starts nothing, the answer says what to add.
    HowLong,
    Stop,
    /// Save the last this many seconds.
    Save(u64),
    Shot,
}

/// The frame: 160 samples, 10 ms.
const FRAME: usize = 160;
/// The loudness history: the last 300 frames, this one included.
const HISTORY: usize = 300;
/// The lead-in: 30 frames before the three loud ones.
const LEAD_IN: usize = 30;

/// Cuts the endless sound of the microphone into sentences, with no Windows calls.
/// Sound goes in as it arrives, in any amounts; finished pieces come out. A piece
/// starts at the third loud frame in a row and takes the 30 frames before those three;
/// it ends after 40 frames without a loud one (80 while it only holds a word like "Dub", at
/// most 500 frames after its start) and is
/// given out when at least 45 frames lie between its start and the last loud one.
/// Loudness is the root of the mean square of a frame; a frame is loud above
/// `max(3 * background, 0.002)`, where the background is the 10th percentile of the
/// loudness of the last 300 frames.
pub struct Splitter {
    /// The sound of the last frame, kept for the next call.
    rest: Vec<f32>,
    /// The loudness of the last 300 frames.
    history: VecDeque<f32>,
    /// The last 33 frames' samples: the 30 before the three loud ones and the three.
    recent: VecDeque<f32>,
    /// The piece being gathered, or None between pieces.
    piece: Option<Piece>,
    /// The loud frames in a row, while no piece is open.
    streak: usize,
}

struct Piece {
    samples: Vec<f32>,
    /// The index of the last loud frame, counted from the piece's start.
    last_loud: usize,
    /// The frames since the last loud one.
    quiet: usize,
    /// The frames since the piece started.
    frames: usize,
}

impl Splitter {
    pub fn new() -> Splitter {
        Splitter {
            rest: Vec::new(),
            history: VecDeque::new(),
            recent: VecDeque::new(),
            piece: None,
            streak: 0,
        }
    }

    /// Takes any amount of samples and returns the pieces that are finished.
    pub fn push(&mut self, samples: &[f32]) -> Vec<Vec<f32>> {
        self.rest.extend_from_slice(samples);
        let mut out = Vec::new();
        while self.rest.len() >= FRAME {
            let frame: Vec<f32> = self.rest.drain(..FRAME).collect();
            if let Some(done) = self.frame(&frame) {
                out.push(done);
            }
        }
        out
    }

    /// One frame of 160 samples: the piece machine, and the piece when it is given out.
    fn frame(&mut self, frame: &[f32]) -> Option<Vec<f32>> {
        let rms = (frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32).sqrt();
        self.history.push_back(rms);
        if self.history.len() > HISTORY {
            self.history.pop_front();
        }
        // The background: the 10th percentile of the last 300 frames, this one included.
        let mut sorted: Vec<f32> = self.history.iter().copied().collect();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let background = sorted[(sorted.len() - 1) / 10];
        let loud = rms > (3.0 * background).max(0.002);

        self.recent.extend(frame.iter().copied());
        while self.recent.len() > (LEAD_IN + 3) * FRAME {
            self.recent.drain(..FRAME);
        }

        let Some(piece) = &mut self.piece else {
            // Between pieces: a piece starts at the third loud frame in a row.
            self.streak = if loud { self.streak + 1 } else { 0 };
            if self.streak == 3 {
                // What is really in `recent`: right after the start there are fewer
                // than 33 frames, and the piece must count those, not promise 33.
                let frames = self.recent.len() / FRAME;
                self.piece = Some(Piece {
                    samples: self.recent.iter().copied().collect(),
                    last_loud: frames - 1,
                    quiet: 0,
                    frames,
                });
            }
            return None;
        };

        piece.samples.extend_from_slice(frame);
        piece.frames += 1;
        if loud {
            piece.last_loud = piece.frames - 1;
            piece.quiet = 0;
        } else {
            piece.quiet += 1;
        }
        // A lone "Dub" is too short for a command: the rest of the sentence gets more time to come.
        let wait = if piece.last_loud < 65 { 80 } else { 40 };
        if piece.quiet < wait && piece.frames < 500 {
            return None;
        }
        // The piece ends. It is given out when at least 45 frames lie between its start
        // and the last loud frame; its end is 20 frames after the last loud one.
        let done = if piece.last_loud >= 45 {
            let end = (piece.last_loud + 21).min(piece.frames) * FRAME;
            Some(piece.samples[..end].to_vec())
        } else {
            None
        };
        self.piece = None;
        self.streak = 0;
        done
    }
}

/// Reads a WAV file: 16 kHz, mono, 16 bit, unknown chunks skipped. Any other format
/// is refused with a message that names what it found.
pub fn read_wav(path: &Path) -> anyhow::Result<Vec<f32>> {
    let bytes = std::fs::read(path).with_context(|| format!("{} could not be read", path.display()))?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        bail!("{} is not a WAV file", path.display());
    }
    let mut fmt: Option<(u16, u16, u16, u32)> = None; // format, channels, bits, rate
    let mut data: Option<(usize, usize)> = None;
    let mut i = 12;
    while i + 8 <= bytes.len() {
        let id = &bytes[i..i + 4];
        let size = u32::from_le_bytes(bytes[i + 4..i + 8].try_into()?) as usize;
        let body = i + 8;
        if body + size > bytes.len() {
            bail!("{} is cut short", path.display());
        }
        match id {
            b"fmt " => {
                if size < 16 {
                    bail!("{} has an fmt chunk that is too small", path.display());
                }
                let format = u16::from_le_bytes(bytes[body..body + 2].try_into()?);
                let channels = u16::from_le_bytes(bytes[body + 2..body + 4].try_into()?);
                let rate = u32::from_le_bytes(bytes[body + 4..body + 8].try_into()?);
                let bits = u16::from_le_bytes(bytes[body + 14..body + 16].try_into()?);
                fmt = Some((format, channels, bits, rate));
            }
            b"data" => data = Some((body, size)),
            _ => {} // unknown chunks are skipped
        }
        i = body + size + (size % 2); // chunks are word-aligned
    }
    let (format, channels, bits, rate) = fmt.context("the file has no fmt chunk")?;
    if format != 1 {
        bail!("{} is not PCM (format {format})", path.display());
    }
    if rate != 16000 {
        bail!("{} is {} Hz, not 16000 Hz", path.display(), rate);
    }
    if channels != 1 {
        bail!("{} has {} channels, not one", path.display(), channels);
    }
    if bits != 16 {
        bail!("{} is {} bit, not 16 bit", path.display(), bits);
    }
    let (start, size) = data.context("the file has no data chunk")?;
    let mut out = Vec::with_capacity(size / 2);
    for chunk in bytes[start..start + size].as_chunks::<2>().0 {
        out.push(i16::from_le_bytes([chunk[0], chunk[1]]) as f32 / 32768.0);
    }
    Ok(out)
}

/// One file from `voice/test` by name.
#[cfg(test)]
pub(crate) fn test_file(name: &str) -> Vec<f32> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("voice/test").join(name);
    read_wav(&path).unwrap_or_else(|e| panic!("{name}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The six test files with one second of silence between them.
    fn the_stream() -> Vec<f32> {
        let silence = vec![0.0f32; 16000];
        let mut stream = Vec::new();
        for name in [
            "dub-record.wav",
            "dub-stop.wav",
            "dub-save-that.wav",
            "dub-screenshot.wav",
            "talk.wav",
            "clicks.wav",
        ] {
            stream.extend_from_slice(&silence);
            stream.extend_from_slice(&test_file(name));
        }
        stream
    }

    /// Pushes the stream in the uneven parts 1, 159, 160 and 4000 samples in turn.
    fn push_in_parts(stream: &[f32]) -> Vec<Vec<f32>> {
        let parts = [1usize, 159, 160, 4000];
        let mut splitter = Splitter::new();
        let mut pieces = Vec::new();
        let mut pos = 0;
        let mut i = 0;
        while pos < stream.len() {
            let n = parts[i % parts.len()];
            pieces.extend(splitter.push(&stream[pos..(pos + n).min(stream.len())]));
            pos += n;
            i += 1;
        }
        pieces
    }

    #[test]
    fn sentences_come_out_of_a_stream() {
        let model = crate::model::Model::new();
        let heard: Vec<Said> = push_in_parts(&the_stream()).iter().filter_map(|p| Some(model.hear(p)?.1)).collect();
        assert_eq!(heard, [Said::HowLong, Said::Stop, Said::Save(30), Said::Shot]);
    }

    #[test]
    fn the_parts_do_not_matter() {
        // The same stream pushed whole and in uneven parts gives the same pieces.
        let stream = the_stream();
        let whole = {
            let mut splitter = Splitter::new();
            splitter.push(&stream)
        };
        let partwise = push_in_parts(&stream);
        assert_eq!(whole.len(), partwise.len(), "the number of pieces differs");
        for (a, b) in whole.iter().zip(&partwise) {
            assert_eq!(a.len(), b.len());
            for (x, y) in a.iter().zip(b) {
                assert!((x - y).abs() < 1e-6, "the samples differ");
            }
        }
    }

    #[test]
    fn a_sentence_right_at_the_start() {
        // This once crashed: silence, then 1 s of tone, then silence, straight after
        // `Splitter::new()`. No crash with any number of silence frames before the
        // tone; a piece comes out from 5 frames on. With 0 and 1 the tone itself
        // counts as background, so no piece is right there.
        for silence_frames in [0usize, 1, 5, 20, 29, 30, 40] {
            let mut stream = vec![0.0f32; silence_frames * FRAME];
            for t in 0..16000 {
                stream.push((t as f32 * 0.05).sin() * 0.2);
            }
            stream.extend(std::iter::repeat_n(0.0, 16000));
            let mut splitter = Splitter::new();
            let pieces = splitter.push(&stream);
            if silence_frames >= 5 {
                assert!(!pieces.is_empty(), "{silence_frames} frames of silence gave no piece");
            }
        }
    }

    #[test]
    fn steady_noise_is_not_a_sentence() {
        // Deterministic noise: one second to settle the background, then twenty more.
        let mut noise = Vec::with_capacity(21 * 16000);
        let mut state = 0x1234u32;
        for _ in 0..21 * 16000 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let x = (state >> 8) as f32 / 8388608.0 - 1.0;
            noise.push(x * 0.03);
        }
        let pieces = push_in_parts(&noise);
        assert_eq!(pieces.len(), 0, "steady noise gave {} pieces", pieces.len());
    }

    #[test]
    fn it_does_not_grow() {
        // Ten minutes of zeros: the splitter must hold less than six seconds of sound.
        let mut splitter = Splitter::new();
        let zeros = vec![0.0f32; 16000];
        for _ in 0..600 {
            splitter.push(&zeros);
        }
        let held = splitter.rest.len() + splitter.recent.len();
        assert!(held < 6 * 16000, "the splitter holds {held} samples");
    }
}

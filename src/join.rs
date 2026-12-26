//! Join the pieces of one saved clip into a single video.
//!
//! The picture is copied, not encoded again: every piece handed over has the same H.264
//! header, no B-frames, and begins with a key picture, so a piece is cut anywhere at its *end* -
//! the old piece's pictures are left out from the moment the next piece begins. The sound is
//! decoded, blended across each join and encoded again, because each file's sound has a run-in.
//!
//! Every sample's time is set anew: its time in the piece plus the length of the film so far.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use crate::mf::make_sample;
use windows::core::{HSTRING, Result};
use windows::Win32::Media::MediaFoundation::{
    MFCreateAttributes, MFCreateMediaType, MFCreateSinkWriterFromURL, MFCreateSourceReaderFromURL,
    MFAudioFormat_PCM, MFMediaType_Audio, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_FRAME_SIZE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SINK_WRITER_DISABLE_THROTTLING,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MFStartup, MF_VERSION, IMFAttributes, IMFSample, IMFMediaType,
    IMFMediaBuffer, IMFSinkWriter, IMFSourceReader,
};

/// One piece to join: its file and the time of its first picture.
pub struct JoinPiece {
    pub path: PathBuf,
    pub start: SystemTime,
}

/// 100 ns units in one second.
const HNS_PER_S: i64 = 10_000_000;

/// The picture's size and its H.264 header.
pub type VideoKind = ((u32, u32), Vec<u8>);

/// The kind of a piece's pictures. Pieces that differ in either cannot be joined, so the
/// caller groups by this: two encoders write different headers for the same size.
pub fn video_kind(path: &Path) -> Result<VideoKind> {
    let reader = unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None) }?;
    let video_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mt = unsafe { reader.GetNativeMediaType(video_idx, 0) }?;
    let size = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }?;
    let mut header = vec![0u8; unsafe { mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }? as usize];
    unsafe { mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None) }?;
    Ok((((size >> 32) as u32, (size & 0xffff_ffff) as u32), header))
}

/// One piece read: its video samples (with their time in the piece), how long its picture runs,
/// its decoded sound, and its native picture type.
struct PieceMedia {
    video: Vec<(i64, IMFSample)>,
    dur: i64,
    audio: Vec<f32>,
    native: IMFMediaType,
}

/// Read one piece: the picture as H.264 samples (native type) and the sound decoded to PCM.
/// The reader numbers the streams its own way (here 0 is the sound, 1 the picture), so the named
/// constants are used, never 0 and 1. Both streams are left on: switching the sound off while the
/// picture is read leaves the reader at the end of the file and it gives no sound afterwards.
fn read_piece(path: &Path) -> Result<PieceMedia> {
    let reader = unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None) }?;
    unsafe {
        let video_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let audio_idx = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;

        // Picture: the reader's own native H.264 type, so the samples come out unmolested.
        let native = reader.GetNativeMediaType(video_idx, 0)?;
        reader.SetCurrentMediaType(video_idx, None, &native)?;

        // Sound: decoded to PCM. If the decoder is not there this fails, the join fails, and the
        // pieces are copied.
        let pcm = MFCreateMediaType()?;
        pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        pcm.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
        pcm.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48000)?;
        pcm.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        reader.SetCurrentMediaType(audio_idx, None, &pcm)?;

        // Picture first; the reader keeps the sound for the second pass.
        let mut video: Vec<(i64, IMFSample)> = Vec::new();
        let mut first_pts: Option<i64> = None;
        let mut dur: i64 = 0;
        while let Some(s) = next_sample(&reader, video_idx)? {
            let pts = s.GetSampleTime()?;
            let base = *first_pts.get_or_insert(pts);
            let len = s.GetSampleDuration().unwrap_or(0);
            dur = dur.max(pts - base + len);
            // All of it is held in memory. A piece is some seconds long; one that got this long
            // is kept as it is by the caller.
            if dur > 600 * HNS_PER_S {
                return Err(windows::core::Error::new(windows::Win32::Foundation::E_INVALIDARG, "longer than 10 minutes"));
            }
            video.push((pts - base, s));
        }

        let mut audio: Vec<f32> = Vec::new();
        while let Some(s) = next_sample(&reader, audio_idx)? {
            audio.extend(read_pcm(&s)?);
        }
        Ok(PieceMedia { video, dur, audio, native })
    }
}

/// The next sample of one stream, or `None` at its end.
fn next_sample(reader: &IMFSourceReader, stream: u32) -> Result<Option<IMFSample>> {
    loop {
        let mut flags = 0u32;
        let mut sample = None;
        unsafe { reader.ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample)) }?;
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            return Ok(None);
        }
        // The reader may come back empty-handed before the end; then it is asked again.
        if sample.is_some() {
            return Ok(sample);
        }
    }
}

/// The sound of one sample as f32 in [-1, 1], interleaved stereo.
fn read_pcm(sample: &IMFSample) -> Result<Vec<f32>> {
    unsafe {
        let buf: IMFMediaBuffer = sample.GetBufferByIndex(0)?;
        let len = buf.GetCurrentLength()? as usize;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        buf.Lock(&mut ptr, None, None)?;
        let bytes = std::slice::from_raw_parts(ptr, len);
        let mut out = Vec::with_capacity(len / 2);
        for chunk in bytes.as_chunks::<2>().0 {
            let v = i16::from_le_bytes([chunk[0], chunk[1]]);
            out.push(v as f32 / 32768.0);
        }
        buf.Unlock()?;
        Ok(out)
    }
}

/// Join `pieces` - in order, each with its first picture's time - into one video at `out_path`.
/// Returns the length of the video. Every piece must have the same picture size.
pub fn join(pieces: &[JoinPiece], out_path: &Path) -> Result<Duration> {
    // The joining thread may be a fresh one (the recorder's loop, or a test); the source reader
    // needs COM on it. com_init_mt is harmless if the thread already has COM.
    crate::record::com_init_mt();
    // Media Foundation must be up before the first read_piece, which creates source readers.
    unsafe { MFStartup(MF_VERSION, 0).ok(); }
    let media: Vec<PieceMedia> = pieces
        .iter()
        .map(|p| read_piece(&p.path))
        .collect::<Result<_>>()?;

    // Where each piece's first picture lands in the film, and how much picture each contributes.
    // A piece is cut where the next begins; if there is a gap the film simply goes on, so a piece
    // never contributes more than it holds.
    let mut offsets = Vec::new();
    let mut contribs = Vec::new();
    let mut total = 0i64;
    for (i, m) in media.iter().enumerate() {
        let contrib = match pieces.get(i + 1) {
            Some(next) => {
                let until_next = next.start.duration_since(pieces[i].start).unwrap_or_default();
                (until_next.as_nanos() as i64 / 100).min(m.dur)
            }
            None => m.dur,
        };
        offsets.push(total);
        contribs.push(contrib);
        total += contrib;
    }

    // The writer: picture copied (the native type is both in and out, so nothing is encoded),
    // sound decoded, then encoded as in every recording.
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 0)?;
        let attrs = attrs.unwrap();
        // Without this, WriteSample waits for ever once one track is some seconds ahead.
        attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;

        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(out_path), None, Some(&attrs))?;

        // The picture is copied: the piece's own native H.264 type is both the stream's type and
        // the input type, so the writer muxes the samples without encoding them.
        let video_stream = writer.AddStream(&media[0].native)?;
        writer.SetInputMediaType(video_stream, &media[0].native, None)?;

        let audio_stream = crate::mf::add_sound(&writer)?;
        writer.BeginWriting()?;

        // Picture: each piece's samples, cut where the next begins, re-timed into the film.
        for (i, m) in media.iter().enumerate() {
            for (pts, sample) in &m.video {
                // A picture that lies less than half a picture's length before the cut is dropped
                // too, so two pictures do not end up only a few milliseconds apart in the film.
                // The last piece runs to the end of its last picture, so nothing of it is dropped.
                let flen = sample.GetSampleDuration().unwrap_or(0);
                if contribs[i] - *pts < flen / 2 {
                    break;
                }
                sample.SetSampleTime(*pts + offsets[i])?;
                writer.WriteSample(video_stream, sample)?;
            }
        }

        // Sound: one continuous track. Each piece's sound is laid down at its place in the film;
        // the old piece's sound leads until 20 ms after the next begins, then 10 ms of blend.
        let master = blend_sound(&media, &offsets, &contribs, total);
        write_sound(&writer, audio_stream, &master)?;

        writer.Finalize()?;
    }
    Ok(Duration::from_nanos((total * 100) as u64))
}

/// Lay every piece's sound into one track, blending across each join.
fn blend_sound(media: &[PieceMedia], offsets: &[i64], contribs: &[i64], total: i64) -> Vec<f32> {
    let frames = (total as f64 / HNS_PER_S as f64 * 48000.0).ceil() as usize;
    let mut master = vec![0.0f32; frames * 2];
    for (i, m) in media.iter().enumerate() {
        let start_s = offsets[i] as f64 / HNS_PER_S as f64;
        let start_sample = (start_s * 48000.0) as usize * 2;
        // Does the previous piece's sound run over this one's start? If it does, the two are blended
        // over the 10 ms that start 20 ms after this one begins. If there was a gap, the previous
        // piece ended before this one starts, so this one begins at once with no fade.
        let overlaps = i > 0 && contribs[i - 1] < media[i - 1].dur;
        for (s, &v) in m.audio.iter().enumerate() {
            let idx = start_sample + s;
            if idx >= master.len() {
                break;
            }
            let t = start_s + s as f64 / (48000.0 * 2.0);
            let mut gain = 1.0f64;
            if overlaps {
                // fade in over [start + 20 ms, start + 30 ms]
                gain *= ((t - start_s - 0.020) / 0.010).clamp(0.0, 1.0);
            }
            if i + 1 < media.len() {
                let next_s = offsets[i + 1] as f64 / HNS_PER_S as f64;
                if t > next_s + 0.020 {
                    gain *= ((next_s + 0.030 - t) / 0.010).clamp(0.0, 1.0);
                }
            }
            master[idx] += v * gain as f32;
        }
    }
    master
}

/// Write the blended track to the writer as 10 ms PCM samples.
fn write_sound(writer: &IMFSinkWriter, stream: u32, master: &[f32]) -> Result<()> {
    let chunk = 480 * 2; // 10 ms, stereo
    let dur = HNS_PER_S / 100; // the shorter rest at the end has it too
    let mut pts = 0i64;
    for c in master.chunks(chunk) {
        let mut bytes = Vec::with_capacity(c.len() * 2);
        for &v in c {
            let s = (v.clamp(-1.0, 1.0) * 32767.0) as i16;
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        unsafe { writer.WriteSample(stream, &make_sample(&bytes, pts, dur)?)? };
        pts += dur;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mf::{Graph, make_texture_sample};

    const W: u32 = 320;
    const H: u32 = 240;
    const FPS: u32 = 30;
    const FRAME_HNS: i64 = 10_000_000 / 30;

    /// Build one piece: `frames` video frames and a 440 Hz tone for the same length.
    pub(crate) fn build_piece(path: &Path, frames: u64) {
        build_piece_with(path, frames, true);
    }

    /// The same, by the graphics card's encoder or the processor's.
    pub(crate) fn build_piece_with(path: &Path, frames: u64, card: bool) {
        let gpu = crate::d3d::create_gpu().expect("D3D11 device");
        let graph =
            Graph::new(path.to_str().unwrap(), W, H, FPS, true, &gpu.device, card).expect("graph");
        let tex = crate::d3d::tests::bgra_texture(&gpu, W, H);
        unsafe {
            let size = W * H * 4;
            for i in 0..frames {
                let s =
                    make_texture_sample(&tex, size, i as i64 * FRAME_HNS, FRAME_HNS).unwrap();
                graph.sink_writer.WriteSample(graph.video_stream, &s).unwrap();
            }
            // Sound: 10 ms PCM chunks of a tone, so the piece really has a track to blend.
            let total_samples = (frames as f64 * FRAME_HNS as f64 / 10_000_000.0 * 48000.0) as usize;
            let mut pts = 0i64;
            let mut written = 0usize;
            let mut phase = 0.0f64;
            while written < total_samples {
                let n = 480.min(total_samples - written);
                let mut bytes = vec![0u8; n * 4];
                for j in 0..n {
                    // Half amplitude, so the blend at a join cannot be hidden by clamping: a join
                    // that is 60 % too loud reads back louder than one that blends to full scale.
                    let v = (phase.sin() * 16383.0) as i16;
                    phase += 2.0 * std::f64::consts::PI * 440.0 / 48000.0;
                    bytes[j * 4..j * 4 + 2].copy_from_slice(&v.to_le_bytes());
                    bytes[j * 4 + 2..j * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
                written += n;
                let dur = n as i64 * 10_000_000 / 48000;
                let s = make_sample(&bytes, pts, dur).unwrap();
                graph
                    .sink_writer
                    .WriteSample(graph.audio_stream.unwrap(), &s)
                    .unwrap();
                pts += dur;
            }
            graph.sink_writer.Finalize().expect("finalize");
        }
    }

    /// Read one stream of a finished file: how many samples, the time the last one ends at, and
    /// every sample's presentation time in order. The reader numbers the streams its own way, so the
    /// named constants are used and both streams are left on.
    fn read_stream_end(path: &Path, video: bool) -> (u64, i64, Vec<i64>) {
        let reader = unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None) }.unwrap();
        unsafe {
            let idx = if video {
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32
            } else {
                MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32
            };
            let mt = reader.GetNativeMediaType(idx, 0).unwrap();
            reader.SetCurrentMediaType(idx, None, &mt).unwrap();

            let mut count = 0u64;
            let mut end = 0i64;
            let mut pts = Vec::new();
            while let Some(s) = next_sample(&reader, idx).unwrap() {
                count += 1;
                let t = s.GetSampleTime().unwrap();
                let dur = s.GetSampleDuration().unwrap_or(0);
                end = t + dur;
                pts.push(t);
            }
            (count, end, pts)
        }
    }

    /// The loudest point of a finished file's sound, as a fraction of full scale. Read the sound
    /// back as PCM and take the biggest absolute value over the whole track.
    fn audio_peak(path: &Path) -> f32 {
        let reader = unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None) }.unwrap();
        unsafe {
            let audio_idx = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
            let pcm = MFCreateMediaType().unwrap();
            pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).unwrap();
            pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).unwrap();
            pcm.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2).unwrap();
            pcm.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48000).unwrap();
            pcm.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).unwrap();
            reader.SetCurrentMediaType(audio_idx, None, &pcm).unwrap();
            let mut peak = 0.0f32;
            while let Some(s) = next_sample(&reader, audio_idx).unwrap() {
                for v in read_pcm(&s).unwrap() {
                    peak = peak.max(v.abs());
                }
            }
            peak
        }
    }

    /// Two pieces that overlap: A runs a second, B starts half a second later. The join must cut A
    /// where B begins, so the film is A's first pictures plus all of B - continuous, no jump back.
    #[test]
    fn two_overlapping_pieces_join_with_a_correct_cut() {
        let dir = std::env::temp_dir().join("join-overlap-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mp4");
        let b = dir.join("b.mp4");
        build_piece(&a, 30); // about a second
        build_piece(&b, 30); // about a second

        // How many pictures each piece holds. Each was written with 30.
        let (acount, _, _) = read_stream_end(&a, true);
        let (bcount, _, _) = read_stream_end(&b, true);

        // B begins 470 ms in. A's pictures run every 33.3 ms, so the one at 466.7 ms lies only
        // 3.3 ms before the cut - close enough that the join must drop it, or it would sit right
        // against B's first picture.
        let t0 = SystemTime::now();
        let pieces = vec![
            JoinPiece { path: a, start: t0 },
            JoinPiece {
                path: b,
                start: t0 + Duration::from_millis(470),
            },
        ];
        let out = dir.join("joined.mp4");
        let dur = join(&pieces, &out).expect("join must succeed");

        let (vcount, vend, vpts) = read_stream_end(&out, true);
        let (_, aend, _) = read_stream_end(&out, false);
        let peak = audio_peak(&out);

        // Each piece holds 30 pictures. The join cuts A where B begins and drops the picture that
        // lies too close to the cut, so A gives up its last 16 pictures and the film holds A's first
        // 14 plus all of B's 30: 44. Without the cut it would hold all 60.
        assert_eq!(acount, 30, "piece A holds a different number of pictures");
        assert_eq!(bcount, 30, "piece B holds a different number of pictures");
        assert_eq!(vcount, 44, "the join did not cut A where B begins");

        // The film really has a picture: the joined file's video stream is the size it was built at.
        // If the streams were read the wrong way round there is no picture at all and this fails.
        assert_eq!(
            crate::join::video_kind(&out).unwrap().0,
            (W, H),
            "the joined file has no picture of the right size"
        );

        // Continuous: no picture jumps back where the pieces meet, and none is left so close to the
        // next that two pictures lie only a few milliseconds apart. A wrong cut leaves A's late
        // pictures in, right up against B's first.
        for pair in vpts.windows(2) {
            assert!(
                pair[1] > pair[0],
                "a picture jumps back at the join: {} then {}",
                pair[0],
                pair[1]
            );
            assert!(
                pair[1] - pair[0] >= 150_000,
                "two pictures are too close at the join: {} hns apart",
                pair[1] - pair[0]
            );
        }
        // The film is about a second and a half long.
        assert!(
            (1400..=1600).contains(&dur.as_millis()),
            "expected about 1500 ms, got {}",
            dur.as_millis()
        );
        // Sound and picture end together, within 0.1 s.
        assert!(
            (vend - aend).abs() < 1_000_000,
            "sound ends at {} but picture at {}",
            aend,
            vend
        );
        // The tone was written at half amplitude. A join that blends to full scale reads back about
        // 0.5; one that is 60 % too loud reads back about 0.8; one with no sound read back reads 0.
        assert!(
            (0.45..=0.55).contains(&peak),
            "the sound is {:.3}, expected about 0.5 (too loud means the join did not blend)",
            peak
        );
    }

    /// An empty folder for one test.
    fn test_dir(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join(format!("join-test-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A piece whose first picture was taken at `ms`.
    fn at(path: &Path, ms: u64) -> JoinPiece {
        JoinPiece { path: path.to_path_buf(), start: SystemTime::UNIX_EPOCH + Duration::from_millis(1_000_000 + ms) }
    }

    fn sample_bytes(sample: &IMFSample) -> Vec<u8> {
        unsafe {
            let buf = sample.ConvertToContiguousBuffer().unwrap();
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut ptr, None, Some(&mut len)).unwrap();
            let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
            buf.Unlock().unwrap();
            bytes
        }
    }

    /// Real films from one piece, two that overlap, two with a gap between them, and three with
    /// both. Every picture must be the copy of the right one, at its own time plus the place its
    /// piece has in the film; a gap is left out, and the sound ends with the picture.
    #[test]
    fn every_picture_of_every_piece_lands_in_its_place() {
        let dir = test_dir("places");
        let (a, b, c) = (dir.join("a.mp4"), dir.join("b.mp4"), dir.join("c.mp4"));
        build_piece(&a, 30); // 1 s
        build_piece(&b, 15); // 500 ms
        build_piece(&c, 20); // 667 ms
        // Per piece: the file, when it began, how many pictures the film takes of it, and where in
        // the film they begin; then the film's length. All in ms. A is cut at 400 ms: 12 pictures.
        type Case<'a> = (&'a str, &'a [(&'a PathBuf, u64, usize, i64)], i64);
        let cases: [Case; 4] = [
            ("one", &[(&a, 0, 30, 0)], 1000),
            ("overlap", &[(&a, 0, 12, 0), (&b, 400, 15, 400)], 900),
            ("gap", &[(&b, 0, 15, 0), (&c, 5000, 20, 500)], 1167),
            ("three", &[(&a, 0, 12, 0), (&b, 400, 15, 400), (&c, 5400, 20, 900)], 1567),
        ];
        let near = |got: i64, want_ms: i64, within_ms: i64| (got - want_ms * 10_000).abs() <= within_ms * 10_000;
        for (name, pieces, length) in cases {
            let out = dir.join(format!("{name}.mp4"));
            let list: Vec<JoinPiece> = pieces.iter().map(|p| at(p.0, p.1)).collect();
            let said = join(&list, &out).expect("join must succeed");
            let film = read_piece(&out).unwrap();
            let mut pictures = film.video.iter();
            for (path, _, count, place) in pieces {
                let source = read_piece(path).unwrap();
                for (i, (time, sample)) in source.video.iter().take(*count).enumerate() {
                    let (got, copy) = pictures.next().unwrap_or_else(|| panic!("{name}: a picture is missing"));
                    assert!(near(got - time, *place, 2), "{name}: picture {i} of the piece at {place} ms is at {got}");
                    // A piece's first picture may carry the stream's header, which the writer moves.
                    if i > 0 {
                        assert!(sample_bytes(copy) == sample_bytes(sample), "{name}: picture {i} is not a copy");
                    }
                }
            }
            assert_eq!(pictures.count(), 0, "{name}: pictures too many");
            assert!(near(film.dur, length, 5), "{name}: the picture lasts {}", film.dur);
            assert!(near((said.as_nanos() / 100) as i64, length, 5), "{name}: join says {said:?}");
            let sound = film.audio.len() as i64 / 2 * HNS_PER_S / 48000;
            assert!(near(sound, length, 100), "{name}: the sound lasts {sound}, the picture {}", film.dur);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The sound without files, every sample of it. Each piece holds 1 s of its own level (left
    /// positive, right negative). Where the next piece begins before a piece ends, the old one leads
    /// for 20 ms more and is then blended over 10 ms; after a gap the next one begins at once.
    #[test]
    fn the_sound_of_each_piece_lies_under_its_picture_and_is_blended() {
        const LEVELS: [f64; 3] = [0.25, 0.5, 0.125];
        // Per piece: where it begins in the film and how much of it is used, in ms.
        let cases: [&[(i64, i64)]; 5] = [
            &[(0, 1000)],
            &[(0, 500), (500, 1000)],
            &[(0, 1000), (1000, 1000)],            // a gap
            &[(0, 500), (500, 500), (1000, 1000)], // the middle one is blended at both ends
            &[(0, 500), (500, 1000), (1500, 750)], // blend, then gap; the last sound is too long
        ];
        for case in cases {
            let media: Vec<PieceMedia> = (0..case.len())
                .map(|i| PieceMedia {
                    video: Vec::new(),
                    dur: HNS_PER_S,
                    audio: [LEVELS[i] as f32, -LEVELS[i] as f32].repeat(48000),
                    native: unsafe { MFCreateMediaType() }.unwrap(),
                })
                .collect();
            let offsets: Vec<i64> = case.iter().map(|p| p.0 * 10_000).collect();
            let contribs: Vec<i64> = case.iter().map(|p| p.1 * 10_000).collect();
            let total_ms = case.iter().map(|p| p.1).sum::<i64>();
            let track = blend_sound(&media, &offsets, &contribs, total_ms * 10_000);
            assert_eq!(track.len(), total_ms as usize * 48 * 2, "{case:?}: the length");
            for (i, &got) in track.iter().enumerate() {
                let ms = i as f64 / 96.0;
                let mut want = LEVELS[0];
                for (k, &(begin, _)) in case.iter().enumerate().skip(1) {
                    let begin = begin as f64;
                    let new = if case[k - 1].1 < 1000 {
                        ((ms - begin - 20.0) / 10.0).clamp(0.0, 1.0)
                    } else if ms >= begin {
                        1.0
                    } else {
                        0.0
                    };
                    want = want * (1.0 - new) + LEVELS[k] * new;
                }
                if i % 2 == 1 {
                    want = -want;
                }
                assert!((got as f64 - want).abs() < 1e-4, "{case:?}: {got} at {ms:.3} ms, expected {want}");
            }
        }
    }

    /// What reached the writer: stream, time, length and samples.
    type Written = std::rc::Rc<std::cell::RefCell<Vec<(u32, i64, i64, Vec<f32>)>>>;

    /// A sink writer that only notes the samples.
    #[windows::core::implement(IMFSinkWriter)]
    struct FakeWriter {
        written: Written,
    }

    impl windows::Win32::Media::MediaFoundation::IMFSinkWriter_Impl for FakeWriter_Impl {
        fn AddStream(&self, _: windows::core::Ref<IMFMediaType>) -> Result<u32> {
            Ok(0)
        }
        fn SetInputMediaType(&self, _: u32, _: windows::core::Ref<IMFMediaType>, _: windows::core::Ref<IMFAttributes>) -> Result<()> {
            Ok(())
        }
        fn BeginWriting(&self) -> Result<()> {
            Ok(())
        }
        fn WriteSample(&self, stream: u32, sample: windows::core::Ref<IMFSample>) -> Result<()> {
            let sample = sample.ok()?;
            let (time, len) = unsafe { (sample.GetSampleTime()?, sample.GetSampleDuration()?) };
            self.written.borrow_mut().push((stream, time, len, read_pcm(sample)?));
            Ok(())
        }
        fn SendStreamTick(&self, _: u32, _: i64) -> Result<()> {
            Ok(())
        }
        fn PlaceMarker(&self, _: u32, _: *const std::ffi::c_void) -> Result<()> {
            Ok(())
        }
        fn NotifyEndOfSegment(&self, _: u32) -> Result<()> {
            Ok(())
        }
        fn Flush(&self, _: u32) -> Result<()> {
            Ok(())
        }
        fn Finalize(&self) -> Result<()> {
            Ok(())
        }
        fn GetServiceForStream(&self, _: u32, _: *const windows::core::GUID, _: *const windows::core::GUID, _: *mut *mut std::ffi::c_void) -> Result<()> {
            Ok(())
        }
        fn GetStatistics(&self, _: u32, _: *mut windows::Win32::Media::MediaFoundation::MF_SINK_WRITER_STATISTICS) -> Result<()> {
            Ok(())
        }
    }

    /// The film's sound goes out in 10 ms samples with no gap between them, as 16 bit; too loud is
    /// cut off and does not wrap round to the other side. The short rest keeps the full 10 ms as its
    /// length. Reading divides by 32768 and writing multiplies by 32767: that is how it is today.
    #[test]
    fn sound_is_written_in_10_ms_samples_and_read_back() {
        unsafe { MFStartup(MF_VERSION, 0).ok(); }
        let written = Written::default();
        let writer: IMFSinkWriter = FakeWriter { written: written.clone() }.into();
        // 2 x 10 ms and a rest of 10 frames, stereo.
        let mut master = [0.5f32, -0.5].repeat(480 + 480 + 10);
        master[0] = 1.5;
        master[1] = -2.0;
        write_sound(&writer, 7, &master).unwrap();

        let got = written.borrow();
        let shape: Vec<_> = got.iter().map(|(stream, time, len, s)| (*stream, *time, *len, s.len())).collect();
        assert_eq!(shape, [(7, 0, 100_000, 960), (7, 100_000, 100_000, 960), (7, 200_000, 100_000, 20)]);
        assert_eq!(got[0].3[..4], [32767.0 / 32768.0, -32767.0 / 32768.0, 16383.0 / 32768.0, -16383.0 / 32768.0]);
        assert_eq!(got[2].3[18..], [16383.0 / 32768.0, -16383.0 / 32768.0]);

        let bytes: Vec<u8> = [i16::MIN, 0, 1, i16::MAX].iter().flat_map(|v| v.to_le_bytes()).collect();
        let sample = make_sample(&bytes, 0, 1).unwrap();
        assert_eq!(read_pcm(&sample).unwrap(), [-1.0, 0.0, 1.0 / 32768.0, 32767.0 / 32768.0]);
    }

    /// The first two pictures of `short`, `secs` seconds apart: what a piece looks like when the
    /// PC slept while it was recorded.
    fn build_sleepy_piece(short: &Path, path: &Path, secs: i64) {
        crate::record::com_init_mt();
        let m = read_piece(short).unwrap();
        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 0).unwrap();
            let attrs = attrs.unwrap();
            // Without this the writer waits for ever for sound beside the late picture.
            attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1).unwrap();
            let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, Some(&attrs)).unwrap();
            let video = writer.AddStream(&m.native).unwrap();
            writer.SetInputMediaType(video, &m.native, None).unwrap();
            let audio = crate::mf::add_sound(&writer).unwrap();
            writer.BeginWriting().unwrap();
            for (i, (_, sample)) in m.video.iter().take(2).enumerate() {
                sample.SetSampleTime(i as i64 * secs * HNS_PER_S).unwrap();
                writer.WriteSample(video, sample).unwrap();
            }
            write_sound(&writer, audio, &[0.0; 9600]).unwrap(); // 100 ms
            writer.Finalize().unwrap();
        }
    }

    /// A piece of more than ten minutes is refused before anything is written: all of it is held in
    /// memory.
    #[test]
    fn a_piece_longer_than_ten_minutes_is_refused() {
        let dir = test_dir("hour");
        let (short, long, out) = (dir.join("short.mp4"), dir.join("long.mp4"), dir.join("joined.mp4"));
        build_piece(&short, 10);
        build_sleepy_piece(&short, &long, 601);
        let err = join(&[at(&short, 0), at(&long, 200)], &out).unwrap_err();
        assert_eq!(err.code(), windows::Win32::Foundation::E_INVALIDARG);
        // The answer to a save shows this text.
        assert_eq!(err.message(), "longer than 10 minutes");
        assert!(!out.exists(), "a video was begun");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One damaged piece fails the whole join, with an error and without a half video, so that the
    /// caller copies the pieces instead of losing one unnoticed.
    #[test]
    fn a_damaged_piece_fails_the_join() {
        let dir = test_dir("damaged");
        let (good, out) = (dir.join("good.mp4"), dir.join("joined.mp4"));
        build_piece(&good, 10);
        let bytes = std::fs::read(&good).unwrap();
        let (cut, junk) = (dir.join("cut.mp4"), dir.join("junk.mp4"));
        std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
        std::fs::write(&junk, b"this is not a video").unwrap();
        for bad in [cut, junk, dir.join("missing.mp4")] {
            assert!(video_kind(&bad).is_err(), "{} has a size", bad.display());
            assert!(join(&[at(&good, 0), at(&bad, 200)], &out).is_err(), "{} was joined", bad.display());
            assert!(!out.exists(), "{} left a half video", bad.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

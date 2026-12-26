//! Media Foundation plumbing: the H.264/AAC -> MP4 sink writer graph.
//! This is the encode+mux half of the Game Bar recorder (BcastDVRBroker's engine).
use windows::Win32::Media::MediaFoundation::{
    IMFSample, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateSinkWriterFromURL, MFMediaType_Audio, MFMediaType_Video, MFAudioFormat_AAC,
    MFAudioFormat_PCM, MFVideoFormat_RGB32, MFVideoFormat_H264, MFStartup, MF_VERSION,
    MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AUDIO_VALID_BITS_PER_SAMPLE, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MFCreateAttributes, MFCreateDXGIDeviceManager, IMFAttributes,
    IMFDXGIDeviceManager, MF_SINK_WRITER_D3D_MANAGER, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MFCreateDXGISurfaceBuffer,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Media::MediaFoundation::IMFSinkWriter;
use windows::core::{HSTRING, Interface, Result};

/// Media Foundation must be started once before any MF API is used.
static MF_INIT: std::sync::Once = std::sync::Once::new();

pub struct Graph {
    pub sink_writer: IMFSinkWriter,
    pub video_stream: u32,
    pub audio_stream: Option<u32>,
    pub fps: u32,
}

/// Two numbers in one attribute: a size or a ratio.
fn pair(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

impl Graph {
    /// Build a sink writer that muxes H.264 video + AAC audio into `path` (MP4).
    /// `device` is the D3D11 device the encoder may use; its manager goes to the sink
    /// writer through the attribute store, together with the hardware-transforms flag.
    pub fn new(
        path: &str,
        width: u32,
        height: u32,
        fps: u32,
        with_audio: bool,
        device: &ID3D11Device,
        card: bool,
    ) -> Result<Graph> {
        MF_INIT.call_once(|| {
            unsafe { MFStartup(MF_VERSION, 0) }.ok();
        });
        unsafe {
            // The device manager lets the sink writer's encoder work on the GPU.
            let mut reset_token = 0u32;
            let mut manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)?;
            let manager = manager.unwrap();
            manager.ResetDevice(device, reset_token)?;

            // Both settings live in the store handed to the sink writer: the manager, and
            // the flag that lets the writer's transforms use the device.
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 0)?;
            let attrs = attrs.unwrap();
            attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &manager)?;
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, card as u32)?;

            let sink_writer = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, Some(&attrs))?;

            // --- video: input ARGB32 (what WGC gives us), output H.264 ---
            let v_in = MFCreateMediaType()?;
            v_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            v_in.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            v_in.SetUINT64(&MF_MT_FRAME_SIZE, pair(width, height))?;
            v_in.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4)?;
            v_in.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
            v_in.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
            v_in.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
            v_in.SetUINT32(&MF_MT_INTERLACE_MODE, 2)?; // progressive

            let v_out = MFCreateMediaType()?;
            v_out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            v_out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            v_out.SetUINT64(&MF_MT_FRAME_SIZE, pair(width, height))?;
            v_out.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
            v_out.SetUINT32(&MF_MT_AVG_BITRATE, 8_000_000)?;
            v_out.SetUINT32(&MF_MT_INTERLACE_MODE, 2)?; // progressive

            let video_stream = sink_writer.AddStream(&v_out)?;
            sink_writer.SetInputMediaType(video_stream, &v_in, None)?;

            let audio_stream = with_audio.then(|| add_sound(&sink_writer)).transpose()?;

            sink_writer.BeginWriting()?;
            Ok(Graph {
                sink_writer,
                video_stream,
                audio_stream,
                fps,
            })
        }
    }
}

/// Add the sound stream to a writer that already has its picture stream: PCM in, AAC out.
pub fn add_sound(writer: &IMFSinkWriter) -> Result<u32> {
    unsafe {
        let a_in = MFCreateMediaType()?;
        a_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        a_in.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        a_in.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
        a_in.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48000)?;
        a_in.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        a_in.SetUINT32(&MF_MT_AUDIO_VALID_BITS_PER_SAMPLE, 16)?;
        a_in.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
        a_in.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 48000 * 4)?;

        let a_out = MFCreateMediaType()?;
        a_out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        a_out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
        a_out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
        a_out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48000)?;
        a_out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24000)?;

        let stream = writer.AddStream(&a_out)?;
        writer.SetInputMediaType(stream, &a_in, None)?;
        Ok(stream)
    }
}

/// Wrap a D3D11 texture into an MF sample: a DXGI surface buffer around the texture.
/// The buffer's length must be set by hand - a texture-backed buffer reports 0, and a
/// sample with length 0 counts as empty.
pub fn make_texture_sample(
    tex: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    length: u32,
    pts: i64,
    duration: i64,
) -> Result<IMFSample> {
    use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
    unsafe {
        let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)?;
        buf.SetCurrentLength(length)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buf)?;
        sample.SetSampleTime(pts)?;
        sample.SetSampleDuration(duration)?;
        Ok(sample)
    }
}

/// Wrap a raw byte buffer into an MF sample with the given presentation time (100ns units).
pub fn make_sample(data: &[u8], pts: i64, duration: i64) -> Result<IMFSample> {
    let len = u32::try_from(data.len()).map_err(|_| windows::Win32::Foundation::E_INVALIDARG)?;
    unsafe {
        let buf = MFCreateMemoryBuffer(len)?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        buf.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        buf.Unlock()?;
        buf.SetCurrentLength(len)?;

        let sample = MFCreateSample()?;
        sample.AddBuffer(&buf)?;
        sample.SetSampleTime(pts)?;
        sample.SetSampleDuration(duration)?;
        Ok(sample)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole path without a window: texture-backed samples (DXGI surface buffers)
    /// through the device-manager sink writer, 30 frames, Finalize, complete moov.
    #[test]
    fn thirty_texture_frames_make_a_finished_mp4() {
        let path =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/smoke-tex.mp4");
        let _ = std::fs::remove_file(&path);
        let gpu = crate::d3d::create_gpu().expect("D3D11 device creation must work here");
        let graph = Graph::new(path.to_str().unwrap(), 320, 240, 30, false, &gpu.device, true)
            .expect("sink writer with device manager must build");
        unsafe {
            let tex = crate::d3d::tests::bgra_texture(&gpu, 320, 240); // one colour
            let sample0 = make_texture_sample(&tex, (320 * 240 * 4) as u32, 0, 333_333)
                .expect("surface-buffer sample must build");
            graph
                .sink_writer
                .WriteSample(graph.video_stream, &sample0)
                .expect("WriteSample must accept the texture frame");
            for i in 1..30u64 {
                let sample =
                    make_texture_sample(&tex, (320 * 240 * 4) as u32, i as i64 * 333_333, 333_333)
                        .expect("surface-buffer sample must build");
                graph
                    .sink_writer
                    .WriteSample(graph.video_stream, &sample)
                    .expect("WriteSample must accept the texture frame");
            }
            graph.sink_writer.Finalize().expect("Finalize must succeed");
        }
        assert!(
            crate::clip::is_finished(&path),
            "the file must end with a complete moov box"
        );
        let size = std::fs::metadata(&path).unwrap().len();
        assert!(size > 1000, "file should hold 30 frames, got {size} bytes");
    }
}


//! WASAPI loopback: capture whatever is playing on the default render endpoint.
//! This is the "system audio" feed the Game Bar recorder mixes into your clips.
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDCLNT_BUFFERFLAGS_SILENT, IAudioCaptureClient,
    IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, EDataFlow, ERole,
    eCapture, eCommunications, eMultimedia, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::core::{PWSTR, Result};

/// Turn a wide string that Windows allocated into a `String` and free it; none at all is an empty one.
/// Windows allocates it, so `CoTaskMemFree` is the only correct way to give it back.
pub unsafe fn pwstr_to_string(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let s = String::from_utf16_lossy(p.as_wide());
    CoTaskMemFree(Some(p.0 as *const std::ffi::c_void));
    s
}

/// The default device for `flow` and `role`, opened for 16-bit PCM. Windows converts the device's
/// mix format to this (AUTOCONVERTPCM), so no manual resampling is needed. `flags` come on top;
/// `buffer` is in 100 ns units.
unsafe fn open(
    flow: EDataFlow,
    role: ERole,
    channels: u16,
    rate: u32,
    flags: u32,
    buffer: i64,
) -> Result<(IMMDeviceEnumerator, IMMDevice, IAudioClient)> {
    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    let device = enumerator.GetDefaultAudioEndpoint(flow, role)?;
    let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
    let frame = channels * 2;
    let wf = WAVEFORMATEX {
        wFormatTag: 1, // PCM
        nChannels: channels,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * frame as u32,
        nBlockAlign: frame,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let flags = flags | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, buffer, 0, &wf, None)?;
    Ok((enumerator, device, client))
}

pub struct Loopback {
    pub client: IAudioClient,
    pub capture: IAudioCaptureClient,
    /// The id of the endpoint this loopback was opened from, so a later check can tell whether it is
    /// still the default device. Two devices are the same when these texts are the same.
    pub device_id: String,
    /// Kept so `still_default` can ask Windows for the default endpoint again without a new
    /// `CoCreateInstance` every check.
    pub enumerator: IMMDeviceEnumerator,
}

/// COM interfaces are `!Send` by default. A loopback is handed over whole to the one sound thread
/// that uses it, and it is not `Clone`, so this is sound here.
unsafe impl Send for Loopback {}

impl Loopback {
    /// The sound is always 48 kHz, 16-bit, stereo: four bytes a frame.
    pub const RATE: u32 = 48000;
    pub const BLOCK_ALIGN: u16 = 4;

    pub fn new() -> Result<Loopback> {
        unsafe {
            // A buffer of 200 ms.
            let (enumerator, device, client) =
                open(eRender, eMultimedia, 2, Self::RATE, AUDCLNT_STREAMFLAGS_LOOPBACK, 2_000_000)?;
            let device_id = pwstr_to_string(device.GetId()?);
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;

            Ok(Loopback {
                client,
                capture,
                device_id,
                enumerator,
            })
        }
    }
}

/// The microphone: the default capture endpoint, 16 kHz, mono, 16 bit. Windows converts
/// the device's mix format to this, so the voice engine gets what it wants.
pub struct Microphone {
    pub client: IAudioClient,
    pub capture: IAudioCaptureClient,
}

impl Microphone {
    pub fn new() -> Result<Microphone> {
        unsafe {
            // Two seconds of buffer: hearing a sentence takes about 0.2 s and sometimes
            // 0.6 s. Whether Windows grants it is untried, so read it back and print it once.
            let (_enumerator, _device, client) = open(eCapture, eCommunications, 1, 16000, 0, 20_000_000)?;
            // GetBufferSize gives audio frames, not bytes; at 16 kHz, 16 frames are
            // one millisecond.
            let granted = client.GetBufferSize()?;
            println!("the microphone buffer is {} ms", granted as f64 / 16.0);
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;

            Ok(Microphone {
                client,
                capture,
            })
        }
    }

    /// Everything waiting in the buffer, as f32 samples; a silent packet is zeros.
    pub fn read(&mut self) -> Result<Vec<f32>> {
        unsafe {
            let mut out = Vec::new();
            loop {
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                if frames == 0 {
                    break;
                }
                if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 {
                    out.resize(out.len() + frames as usize, 0.0);
                } else {
                    let bytes = std::slice::from_raw_parts(data, frames as usize * 2);
                    for pair in bytes.as_chunks::<2>().0 {
                        out.push(i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32768.0);
                    }
                }
                self.capture.ReleaseBuffer(frames)?;
            }
            Ok(out)
        }
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;
    use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL, HANDLE};
    use windows::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_SHAREMODE, IAudioCaptureClient_Impl,
        IAudioClient_Impl,
    };
    use windows::core::{GUID, HRESULT, implement};

    /// A microphone's buffer made of packets: the samples and their flags.
    #[implement(IAudioCaptureClient)]
    struct FakeCapture {
        packets: RefCell<VecDeque<(Vec<i16>, u32)>>,
    }

    impl IAudioCaptureClient_Impl for FakeCapture_Impl {
        fn GetBuffer(&self, data: *mut *mut u8, frames: *mut u32, flags: *mut u32, _: *mut u64, _: *mut u64) -> Result<()> {
            let packets = self.packets.borrow();
            unsafe {
                match packets.front() {
                    Some((samples, f)) => {
                        *data = samples.as_ptr() as *mut u8;
                        *frames = samples.len() as u32;
                        *flags = *f;
                    }
                    None => {
                        *frames = 0;
                        *flags = 0;
                    }
                }
            }
            Ok(())
        }
        /// Like Windows: the whole packet has to be given back.
        fn ReleaseBuffer(&self, frames: u32) -> Result<()> {
            match self.packets.borrow_mut().pop_front() {
                Some((samples, _)) if samples.len() == frames as usize => Ok(()),
                _ => Err(E_INVALIDARG.into()),
            }
        }
        fn GetNextPacketSize(&self) -> Result<u32> {
            Ok(self.packets.borrow().front().map_or(0, |p| p.0.len() as u32))
        }
    }

    /// The device behind it; only `Stop` does something.
    #[implement(IAudioClient)]
    struct FakeClient {
        stopped: Rc<Cell<bool>>,
    }

    impl IAudioClient_Impl for FakeClient_Impl {
        fn Initialize(&self, _: AUDCLNT_SHAREMODE, _: u32, _: i64, _: i64, _: *const WAVEFORMATEX, _: *const GUID) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn GetBufferSize(&self) -> Result<u32> {
            Err(E_NOTIMPL.into())
        }
        fn GetStreamLatency(&self) -> Result<i64> {
            Err(E_NOTIMPL.into())
        }
        fn GetCurrentPadding(&self) -> Result<u32> {
            Err(E_NOTIMPL.into())
        }
        fn IsFormatSupported(&self, _: AUDCLNT_SHAREMODE, _: *const WAVEFORMATEX, _: *mut *mut WAVEFORMATEX) -> HRESULT {
            E_NOTIMPL
        }
        fn GetMixFormat(&self) -> Result<*mut WAVEFORMATEX> {
            Err(E_NOTIMPL.into())
        }
        fn GetDevicePeriod(&self, _: *mut i64, _: *mut i64) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn Start(&self) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn Stop(&self) -> Result<()> {
            self.stopped.set(true);
            Ok(())
        }
        fn Reset(&self) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn SetEventHandle(&self, _: HANDLE) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn GetService(&self, _: *const GUID, _: *mut *mut std::ffi::c_void) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
    }

    /// All waiting packets in order, 16-bit samples as f32 from -1 to just under 1. A silent packet
    /// is zeros whatever its bytes hold; any other flag still means sound. And the microphone is
    /// let go of at the end.
    #[test]
    fn the_microphone_gives_every_packet_as_f32() {
        let silent = AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;
        let gap = AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32;
        let stopped = Rc::new(Cell::new(false));
        let client: IAudioClient = FakeClient { stopped: stopped.clone() }.into();
        let capture: IAudioCaptureClient = FakeCapture {
            packets: RefCell::new(VecDeque::from([
                (vec![0, 16384, -16384], 0),
                (vec![1234, 1234], silent),
                (vec![i16::MAX, i16::MIN], gap),
                (vec![1234], silent | gap),
                (vec![1], 0),
            ])),
        }
        .into();
        let mut mic = Microphone { client, capture };
        assert_eq!(
            mic.read().unwrap(),
            [0.0, 0.5, -0.5, 0.0, 0.0, 32767.0 / 32768.0, -1.0, 0.0, 1.0 / 32768.0]
        );
        assert!(mic.read().unwrap().is_empty(), "a packet came twice");
        assert!(!stopped.get());
        drop(mic);
        assert!(stopped.get(), "the microphone stays on");
    }

    /// The text up to its zero, also when it is empty or not valid UTF-16. The memory is
    /// Windows' own, as the function frees it.
    #[test]
    fn a_windows_text_becomes_a_string() {
        let read = |units: &[u16]| unsafe {
            let p = windows::Win32::System::Com::CoTaskMemAlloc(units.len() * 2) as *mut u16;
            assert!(!p.is_null());
            std::ptr::copy_nonoverlapping(units.as_ptr(), p, units.len());
            pwstr_to_string(PWSTR(p))
        };
        let id = "{0.0.0.00000000}.{Zwölf 🎧}";
        let units: Vec<u16> = id.encode_utf16().chain([0, 'x' as u16]).collect();
        assert_eq!(read(&units), id);
        assert_eq!(read(&[0]), "");
        assert_eq!(unsafe { pwstr_to_string(PWSTR::null()) }, "");
        assert_eq!(read(&[0xD800, 'a' as u16, 0]), "\u{FFFD}a");
    }
}

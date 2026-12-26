//! Windows.Graphics.Capture: turn an HWND into a frame source.
//!
//! This is the exact frame path the real Game Bar uses - `IGraphicsCaptureItemInterop`
//! is the COM interface hanging off the `GraphicsCaptureItem` activation factory.
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{E_FAIL, HWND};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
};
use windows::core::Interface;

/// A live capture source for one window.
pub struct CaptureSource {
    /// Never read: it keeps the captured item alive as long as the session. Nobody has tested
    /// whether the session does that by itself, so it stays.
    pub _item: GraphicsCaptureItem,
    pub frame_pool: Direct3D11CaptureFramePool,
    pub session: GraphicsCaptureSession,
    pub width: u32,
    pub height: u32,
    /// The window being recorded, so the grabber can tell when it closes.
    pub hwnd: HWND,
}

impl CaptureSource {
    /// Create a capture item for `hwnd` and start a free-threaded frame pool on `device`.
    pub fn for_window(
        hwnd: HWND,
        device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    ) -> windows::core::Result<CaptureSource> {
        unsafe {
            let interop: IGraphicsCaptureItemInterop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop.CreateForWindow(hwnd)?;

            let size = item.Size()?;
            let width = size.Width as u32;
            let height = size.Height as u32;
            if width == 0 || height == 0 {
                return Err(E_FAIL.into());
            }

            // WGC wants a WinRT device: ID3D11Device -> IDXGIDevice -> WinRT IDirect3DDevice.
            let dxgi_device: windows::Win32::Graphics::Dxgi::IDXGIDevice = device.cast()?;
            let winrt_device: windows::core::IInspectable =
                windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice(
                    &dxgi_device,
                )?;
            let direct3d_device: windows::Graphics::DirectX::Direct3D11::IDirect3DDevice =
                winrt_device.cast()?;
            // The pool is created at the virtual screen size - the bounding box of every
            // monitor - so it is never too small for the window. WGC delivers a frame only
            // when the content changes, so a pool that has to grow after a resize can leave
            // the window drawing at its new size while the pool is still small, and no new
            // frame ever arrives to replace the stale one. It is also never smaller than the
            // window it starts with, in case the virtual-screen metrics come back short.
            let pool_size = SizeInt32 {
                Width: size.Width.max(GetSystemMetrics(SM_CXVIRTUALSCREEN)),
                Height: size.Height.max(GetSystemMetrics(SM_CYVIRTUALSCREEN)),
            };
            let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &direct3d_device,
                windows::Graphics::DirectX::DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                pool_size,
            )?;
            let session = frame_pool.CreateCaptureSession(&item)?;

            Ok(CaptureSource {
                _item: item,
                frame_pool,
                session,
                width,
                height,
                hwnd,
            })
        }
    }

    /// Start the capture. Kept out of `for_window` so the recorder can build its encoder first and
    /// start the capture last: the first picture is then fresh, and the film does not jump back by
    /// the time the encoder took to build.
    pub fn start(&self) -> windows::core::Result<()> {
        // Ask Windows not to draw its coloured capture frame around the window. An older Windows may
        // not know the call; a frame is no reason to refuse a recording, so its error is ignored.
        let _ = self.session.SetIsBorderRequired(false);
        self.session.StartCapture()
    }
}

impl Drop for CaptureSource {
    fn drop(&mut self) {
        // WGC keeps capturing, and the pool's surfaces allocated, until it is told the capture
        // is over: dropping the struct alone only releases the COM references and never calls
        // Close, so a clip piece could leave its whole pool - as large as all the screens -
        // behind. Close the session first, which stops the capture loop, then the pool, which
        // releases its surfaces. The item is only a handle to the window and is not closable.
        // A Close that fails usually means the capture already ended, for example the window
        // closed; the COM references release the objects either way.
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

/// Capture a single frame as a packed BGRA8 buffer (for screenshots).
pub fn grab_frame_bgra(
    source: &CaptureSource,
    gpu: &crate::d3d::Gpu,
) -> windows::core::Result<(Vec<u8>, u32, u32)> {
    // TryGetNextFrame errors while no new frame is ready; wait up to 5 s for the first one.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let frame = loop {
        match source.frame_pool.TryGetNextFrame() {
            Ok(f) => break f,
            Err(_) => {
                if std::time::Instant::now() >= deadline {
                    return Err(E_FAIL.into());
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    };
    unsafe {
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let tex: ID3D11Texture2D = access.GetInterface()?;
        let size = frame.ContentSize()?;
        let fw = size.Width as u32;
        let fh = size.Height as u32;
        // The frame is as large as all screens together, and the window may have changed size since
        // the capture was made: read no more than the window's size then, and give the size back
        // with the pixels, because the file must be saved as cw x ch, not as the window's old size.
        let cw = fw.min(source.width);
        let ch = fh.min(source.height);
        let staging = crate::d3d::create_staging(&gpu.device, cw, ch)?;
        Ok((read_bgra_region(&gpu.context, &tex, &staging, cw, ch)?, cw, ch))
    }
}

/// Copy the top-left `cw x ch` of `src` into `staging` and read it back as packed BGRA.
///
/// CopyResource would need the two textures to be the same size; the frame from Windows is as
/// large as all screens together while staging is as large as the window, so CopyResource copied
/// nothing and reported no error. CopySubresourceRegion copies just the window's part.
pub fn read_bgra_region(
    context: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    src: &ID3D11Texture2D,
    staging: &ID3D11Texture2D,
    cw: u32,
    ch: u32,
) -> windows::core::Result<Vec<u8>> {
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BOX, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    };
    unsafe {
        let src_box = D3D11_BOX { right: cw, bottom: ch, back: 1, ..Default::default() };
        context.CopySubresourceRegion(staging, 0, 0, 0, 0, src, 0, Some(&src_box));
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;

        let mut bgra = vec![0u8; (cw * ch * 4) as usize];
        let row_bytes = (cw * 4) as usize;
        for row in 0..ch as usize {
            let src_row = (mapped.pData as *const u8).add(row * mapped.RowPitch as usize);
            let dst = bgra.as_mut_ptr().add(row * row_bytes);
            std::ptr::copy_nonoverlapping(src_row, dst, row_bytes);
        }
        context.Unmap(staging, 0);
        Ok(bgra)
    }
}

#[cfg(test)]
mod tests {
    use super::read_bgra_region;
    use crate::d3d::tests::texture_of;

    // The frame from Windows is as large as all screens together, staging only as large as the
    // window. CopyResource needs equal sizes, so it copied nothing and the screenshot was all zeros.
    // No window is needed: a screen-sized texture stands in for the frame.
    #[test]
    fn a_window_sized_staging_gets_the_windows_part_of_a_screen_sized_frame() {
        let gpu = crate::d3d::create_gpu().expect("D3D11 device creation must work here");
        let (sw, sh, ww, wh) = (1920u32, 1080u32, 320u32, 240u32);
        // The window's part (top-left ww x wh) is red; the rest of the screen is blue.
        let mut pixels = vec![0u8; (sw * sh * 4) as usize];
        for px in pixels.as_chunks_mut::<4>().0 {
            px[0] = 255; // B -> blue over the whole screen
        }
        for row in 0..wh {
            for col in 0..ww {
                let i = ((row * sw + col) * 4) as usize;
                pixels[i] = 0;
                pixels[i + 1] = 0;
                pixels[i + 2] = 255; // R -> red in the window's part
                pixels[i + 3] = 255;
            }
        }
        let src = texture_of(&gpu, sw, sh, &pixels);
        let staging = crate::d3d::create_staging(&gpu.device, ww, wh).unwrap();

        let bgra = read_bgra_region(&gpu.context, &src, &staging, ww, wh).unwrap();
        assert_eq!(bgra.len(), (ww * wh * 4) as usize);
        assert!(
            !bgra.iter().all(|&b| b == 0),
            "the staging stayed empty: the frame's part was never copied"
        );
        for (i, px) in bgra.as_chunks::<4>().0.iter().enumerate() {
            assert_eq!(
                px,
                &[0, 0, 255, 255],
                "pixel {} is not the window's red: {:?}",
                i,
                px
            );
        }
    }

    /// Every pixel is different, the sizes are odd and the part is smaller than both textures, as
    /// when the window shrank: a wrong row length, or width and height swapped, shows here and not
    /// in the one-colour test above.
    #[test]
    fn every_pixel_of_the_part_lands_in_its_place() {
        let gpu = crate::d3d::create_gpu().expect("D3D11 device creation must work here");
        let pixels_of = |w: u32, h: u32| -> Vec<u8> {
            (0..h).flat_map(|y| (0..w).flat_map(move |x| [x as u8, y as u8, (x ^ y) as u8, 255])).collect()
        };
        let src = texture_of(&gpu, 97, 61, &pixels_of(97, 61));
        let staging = crate::d3d::create_staging(&gpu.device, 50, 40).unwrap();
        let part = read_bgra_region(&gpu.context, &src, &staging, 33, 21).unwrap();
        assert!(part == pixels_of(33, 21), "the part is not the top-left 33 x 21 pixels, packed");
    }
}

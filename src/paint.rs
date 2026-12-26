//! Smooth drawing for Dub's own windows: rounded shapes with a soft shadow, icons and text, drawn
//! with Direct2D into a picture with see-through pixels, which `UpdateLayeredWindow` puts on the
//! screen. It is drawn by the processor, so a game keeps the whole graphics card.
//! Measures are units: 1 unit is 1 pixel at 96 dpi.

use std::cell::OnceCell;
use std::ffi::c_void;
use std::ptr::null_mut;

use windows::core::{w, Result, BOOL, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetMonitorInfoW, MonitorFromWindow,
    SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS,
    HBITMAP, HDC, HGDIOBJ, MONITORINFO, MONITOR_FROM_FLAGS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DispatchMessageW, GetMessageW, LoadCursorW, RegisterClassExW, SetWindowPos, TranslateMessage,
    UpdateLayeredWindow, IDC_ARROW, MSG, SWP_NOACTIVATE, SWP_NOSIZE, ULW_ALPHA, WINDOW_EX_STYLE, WINDOW_STYLE,
    WNDCLASSEXW, WNDPROC, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows_numerics::{Matrix3x2, Vector2};

// The colours of the design.
pub(crate) const BG: u32 = 0x1c1c1e;
pub(crate) const FILL: u32 = 0x2c2c2e;
pub(crate) const RAISED: u32 = 0x636366;
pub(crate) const LINE: u32 = 0x3a3a3c;
pub(crate) const WHITE: u32 = 0xffffff;
pub(crate) const TEXT: u32 = 0xf5f5f7;
pub(crate) const SOFT: u32 = 0xa1a1a6;
pub(crate) const OFF: u32 = 0x6c6c70;
pub(crate) const GREEN: u32 = 0x30d158;
pub(crate) const RED: u32 = 0xff453a;

/// The room for the shadow on every side of a picture.
pub(crate) const MARGIN: i32 = 44;

// The icons: SVG paths with a space between all parts. M, L, H, V, h, v, l, a and z are known.
pub(crate) const I_SAVE: &str = "M 4 11 a 7 7 0 1 0 2.2 -5.1 L 4 8 M 4 4 v 4 h 4 M 11 7.5 V 11 l 2.5 1.5";
pub(crate) const I_SHOT: &str = "M 3 7 V 5 a 2 2 0 0 1 2 -2 h 2 M 15 3 h 2 a 2 2 0 0 1 2 2 v 2 M 19 15 v 2 a 2 2 0 0 1 -2 2 h -2 \
    M 7 19 H 5 a 2 2 0 0 1 -2 -2 v -2 M 8 11 a 3 3 0 1 0 6 0 a 3 3 0 1 0 -6 0 z";
pub(crate) const I_MIC: &str = "M 7 5 a 3 3 0 0 1 6 0 v 4 a 3 3 0 0 1 -6 0 z M 4 9.5 a 6 6 0 0 0 12 0 M 10 15.5 V 18";
pub(crate) const I_SOUND: &str =
    "M 3 7.5 v 5 h 3 L 10 16 V 4 L 6 7.5 z M 13 7.5 a 3.5 3.5 0 0 1 0 5 M 15.2 5 a 7 7 0 0 1 0 10";
pub(crate) const I_MUTE: &str = "M 3 7.5 v 5 h 3 L 10 16 V 4 L 6 7.5 z M 13.5 8 l 4 4 M 17.5 8 l -4 4";
pub(crate) const I_MIX: &str = "M 3 6 h 7 M 14 6 h 3 M 3 14 h 3 M 10 14 h 7 M 10 6 a 2 2 0 1 0 4 0 a 2 2 0 1 0 -4 0 z \
    M 6 14 a 2 2 0 1 0 4 0 a 2 2 0 1 0 -4 0 z";
pub(crate) const I_GEAR: &str = "M 5 10 a 5 5 0 1 0 10 0 a 5 5 0 1 0 -10 0 z M 8.5 10 a 1.5 1.5 0 1 0 3 0 a 1.5 1.5 0 1 0 -3 0 z \
    M 10 5 V 2.6 M 10 15 v 2.4 M 5 10 H 2.6 M 15 10 h 2.4 M 13.5 6.5 l 1.7 -1.7 M 13.5 13.5 l 1.7 1.7 M 6.5 13.5 l -1.7 1.7 M 6.5 6.5 L 4.8 4.8";
pub(crate) const I_TICK: &str = "M 3.5 8.5 l 3 3 l 6 -7";
const I_BAD: &str = "M 1.5 8 a 6.5 6.5 0 1 0 13 0 a 6.5 6.5 0 1 0 -13 0 z M 8 4.8 v 3.7 M 8 11 v 0.1";

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Align {
    Left,
    Centre,
    Right,
}

struct Tools {
    d2: ID2D1Factory,
    dw: IDWriteFactory,
    font: PCWSTR,
}

thread_local! {
    static TOOLS: OnceCell<Tools> = const { OnceCell::new() };
}

fn with_tools<T>(f: impl FnOnce(&Tools) -> Result<T>) -> Result<T> {
    TOOLS.with(|cell| {
        if cell.get().is_none() {
            let tools = unsafe {
                let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
                // Windows 11's font; Windows 10 has only the older one.
                let mut font = w!("Segoe UI Variable Text");
                let (mut fonts, mut index, mut there) = (None, 0, BOOL(0));
                dw.GetSystemFontCollection(&mut fonts, false)?;
                if let Some(fonts) = fonts {
                    fonts.FindFamilyName(font, &mut index, &mut there)?;
                }
                if !there.as_bool() {
                    font = w!("Segoe UI");
                }
                Tools { d2: D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?, dw, font }
            };
            let _ = cell.set(tools);
        }
        f(cell.get().unwrap())
    })
}

/// One line of text; too long for `w`, it ends in dots. In a clock all digits are equally wide,
/// so it does not wobble as it counts.
fn layout(t: &Tools, text: &str, w: f32, h: f32, size: f32, weight: i32, align: Align) -> Result<IDWriteTextLayout> {
    unsafe {
        let format = t.dw.CreateTextFormat(t.font, None, DWRITE_FONT_WEIGHT(weight),
            DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        format.SetTextAlignment(match align {
            Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
            Align::Centre => DWRITE_TEXT_ALIGNMENT_CENTER,
            Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
        })?;
        let dots = t.dw.CreateEllipsisTrimmingSign(&format)?;
        let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
        format.SetTrimming(&trim, &dots)?;
        let text: Vec<u16> = text.encode_utf16().collect();
        let layout = t.dw.CreateTextLayout(&text, &format, w, h)?;
        if text.contains(&(b':' as u16)) {
            let digits = t.dw.CreateTypography()?;
            digits.AddFontFeature(DWRITE_FONT_FEATURE { nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, parameter: 1 })?;
            layout.SetTypography(&digits, DWRITE_TEXT_RANGE { startPosition: 0, length: text.len() as u32 })?;
        }
        Ok(layout)
    }
}

pub(crate) fn text_width(text: &str, size: f32, weight: i32) -> Result<f32> {
    with_tools(|t| unsafe {
        let mut m = DWRITE_TEXT_METRICS::default();
        layout(t, text, 4000.0, 100.0, size, weight, Align::Left)?.GetMetrics(&mut m)?;
        Ok(m.widthIncludingTrailingWhitespace)
    })
}

/// What a drawing function draws with; its point 0,0 is the shape's corner, inside the margin.
pub(crate) struct Painter<'a> {
    tools: &'a Tools,
    rt: ID2D1DCRenderTarget,
    k: f32,
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h }
}

impl Painter<'_> {
    fn brush(&self, col: u32, alpha: f32) -> Result<ID2D1SolidColorBrush> {
        let part = |shift: u32| (col >> shift & 255) as f32 / 255.0;
        let col = D2D1_COLOR_F { r: part(16), g: part(8), b: part(0), a: alpha };
        unsafe { self.rt.CreateSolidColorBrush(&col, None) }
    }

    /// A filled rectangle with round corners; a radius of half its side makes it a circle.
    pub(crate) fn fill(&self, x: f32, y: f32, w: f32, h: f32, r: f32, col: u32) -> Result<()> {
        self.fill_alpha(x, y, w, h, r, col, 1.0)
    }

    fn fill_alpha(&self, x: f32, y: f32, w: f32, h: f32, r: f32, col: u32, alpha: f32) -> Result<()> {
        let shape = D2D1_ROUNDED_RECT { rect: rect(x, y, w, h), radiusX: r, radiusY: r };
        unsafe { self.rt.FillRoundedRectangle(&shape, &self.brush(col, alpha)?) };
        Ok(())
    }

    /// The outline that shows where the keyboard is.
    pub(crate) fn outline(&self, x: f32, y: f32, w: f32, h: f32, r: f32) -> Result<()> {
        let shape = D2D1_ROUNDED_RECT { rect: rect(x - 1.0, y - 1.0, w + 2.0, h + 2.0), radiusX: r + 1.0, radiusY: r + 1.0 };
        unsafe { self.rt.DrawRoundedRectangle(&shape, &self.brush(TEXT, 1.0)?, 2.0, None) };
        Ok(())
    }

    /// A surface: shadow, a thin light edge, and the grey itself.
    pub(crate) fn surface(&self, x: f32, y: f32, w: f32, h: f32, r: f32) -> Result<()> {
        let pad = MARGIN as f32;
        let (sw, sh, pixels) = shadow(w * self.k, h * self.k, r * self.k, pad * self.k, 16.0 * self.k);
        let props = D2D1_BITMAP_PROPERTIES { pixelFormat: FORMAT, dpiX: 96.0, dpiY: 96.0 };
        let size = D2D_SIZE_U { width: sw as u32, height: sh as u32 };
        let place = rect(x - pad, y - pad + 12.0, sw as f32 / self.k, sh as f32 / self.k);
        unsafe {
            let picture = self.rt.CreateBitmap(size, Some(pixels.as_ptr() as *const c_void), sw as u32 * 4, &props)?;
            self.rt.DrawBitmap(&picture, Some(&place), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
        }
        self.fill_alpha(x - 1.0, y - 1.0, w + 2.0, h + 2.0, r + 1.0, WHITE, 0.09)?;
        self.fill(x, y, w, h, r, BG)
    }

    pub(crate) fn text(&self, text: &str, x: f32, y: f32, w: f32, h: f32, size: f32, weight: i32, col: u32, align: Align) -> Result<()> {
        let layout = layout(self.tools, text, w, h, size, weight, align)?;
        unsafe { self.rt.DrawTextLayout(Vector2 { X: x, Y: y }, &layout, &self.brush(col, 1.0)?, D2D1_DRAW_TEXT_OPTIONS_CLIP) };
        Ok(())
    }

    /// One of the icons above, its own 0,0 at x,y.
    pub(crate) fn icon(&self, path: &str, x: f32, y: f32, width: f32, col: u32) -> Result<()> {
        unsafe {
            let shape = self.tools.d2.CreatePathGeometry()?;
            let sink = shape.Open()?;
            let mut parts = path.split_whitespace();
            let (mut at, mut open) = (Vector2 { X: x, Y: y }, false);
            while let Some(command) = parts.next() {
                let mut n = || parts.next().and_then(|p| p.parse::<f32>().ok()).expect("a number in an icon");
                match command {
                    "M" => {
                        if open {
                            sink.EndFigure(D2D1_FIGURE_END_OPEN);
                        }
                        at = Vector2 { X: x + n(), Y: y + n() };
                        sink.BeginFigure(at, D2D1_FIGURE_BEGIN_HOLLOW);
                        open = true;
                        continue;
                    }
                    "z" => {
                        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                        open = false;
                        continue;
                    }
                    "a" => {
                        let size = D2D_SIZE_F { width: n(), height: n() };
                        let (angle, large, sweep) = (n(), n(), n());
                        at = Vector2 { X: at.X + n(), Y: at.Y + n() };
                        sink.AddArc(&D2D1_ARC_SEGMENT {
                            point: at,
                            size,
                            rotationAngle: angle,
                            sweepDirection: if sweep == 1.0 { D2D1_SWEEP_DIRECTION_CLOCKWISE } else { D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE },
                            arcSize: if large == 1.0 { D2D1_ARC_SIZE_LARGE } else { D2D1_ARC_SIZE_SMALL },
                        });
                        continue;
                    }
                    "L" => at = Vector2 { X: x + n(), Y: y + n() },
                    "l" => at = Vector2 { X: at.X + n(), Y: at.Y + n() },
                    "H" => at.X = x + n(),
                    "h" => at.X += n(),
                    "V" => at.Y = y + n(),
                    "v" => at.Y += n(),
                    other => panic!("an icon with {other}"),
                }
                sink.AddLine(at);
            }
            if open {
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
            }
            sink.Close()?;
            let round = D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                dashCap: D2D1_CAP_STYLE_ROUND,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 10.0,
                ..Default::default()
            };
            let style = self.tools.d2.CreateStrokeStyle(&round, None)?;
            self.rt.DrawGeometry(&shape, &self.brush(col, 1.0)?, width, &style);
        }
        Ok(())
    }
}

const FORMAT: D2D1_PIXEL_FORMAT =
    D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED };

/// The blurred shadow of a rounded rectangle, 45 % black, with `pad` pixels round it.
fn shadow(w: f32, h: f32, r: f32, pad: f32, sigma: f32) -> (usize, usize, Vec<u32>) {
    let (pw, ph) = ((w + 2.0 * pad).ceil() as usize, (h + 2.0 * pad).ceil() as usize);
    let mut mask = vec![0f32; pw * ph];
    for y in 0..ph {
        for x in 0..pw {
            // How far this pixel is outside the shape; within half a pixel it is partly covered.
            let dx = (x as f32 + 0.5 - pad - w / 2.0).abs() - w / 2.0 + r;
            let dy = (y as f32 + 0.5 - pad - h / 2.0).abs() - h / 2.0 + r;
            let out = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r;
            mask[y * pw + x] = (0.5 - out).clamp(0.0, 1.0);
        }
    }
    // Three box blurs each way are the soft blur a browser draws.
    let box_size = (sigma * 1.88 + 0.5) as usize | 1;
    for _ in 0..3 {
        mask = blur_and_turn(&mask, pw, ph, box_size);
        mask = blur_and_turn(&mask, ph, pw, box_size);
    }
    (pw, ph, mask.iter().map(|m| ((m * 0.45 * 255.0 + 0.5) as u32) << 24).collect())
}

/// Blur every row and return the picture turned on its side, so the next call blurs the columns.
fn blur_and_turn(from: &[f32], w: usize, h: usize, size: usize) -> Vec<f32> {
    let mut to = vec![0f32; from.len()];
    let half = size / 2;
    for y in 0..h {
        let row = &from[y * w..(y + 1) * w];
        let mut sum: f32 = row.iter().take(half).sum();
        for x in 0..w {
            if x + half < w {
                sum += row[x + half];
            }
            if x > half {
                sum -= row[x - half - 1];
            }
            to[x * h + y] = sum / size as f32;
        }
    }
    to
}

/// A finished picture with see-through pixels.
pub(crate) struct Picture {
    dc: HDC,
    bitmap: HBITMAP,
    before: HGDIOBJ,
    #[cfg_attr(not(test), allow(dead_code))]
    bits: *mut u32,
    pub w: i32,
    pub h: i32,
}

impl Drop for Picture {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.before);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

impl Picture {
    /// Put it on a layered window, its corner (the shadow's) at x,y on the screen.
    pub(crate) fn show(&self, hwnd: HWND, x: i32, y: i32) -> Result<()> {
        let (place, size) = (POINT { x, y }, SIZE { cx: self.w, cy: self.h });
        unsafe {
            UpdateLayeredWindow(hwnd, None, Some(&place), Some(&size), Some(self.dc), Some(&POINT::default()),
                COLORREF(0), Some(&blend(255)), ULW_ALPHA)
        }
    }

    #[cfg(test)]
    pub(crate) fn pixels(&self) -> &[u32] {
        unsafe { std::slice::from_raw_parts(self.bits, (self.w * self.h) as usize) }
    }
}

fn blend(alpha: u8) -> BLENDFUNCTION {
    BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 }
}

/// Make a window that already shows a picture lighter; the picture stays.
pub(crate) fn fade(hwnd: HWND, alpha: u8) {
    unsafe {
        let _ = UpdateLayeredWindow(hwnd, None, None, None, None, None, COLORREF(0), Some(&blend(alpha)), ULW_ALPHA);
    }
}

/// Draw a picture of w x h units, plus the margin for the shadow.
pub(crate) fn picture(w: i32, h: i32, dpi: u32, draw: impl FnOnce(&Painter) -> Result<()>) -> Result<Picture> {
    with_tools(|tools| unsafe {
        let pixels = |units: i32| ((units + 2 * MARGIN) * dpi as i32 + 95) / 96;
        let (w, h) = (pixels(w), pixels(h));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = null_mut();
        let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
        let dc = CreateCompatibleDC(None);
        let made = Picture { dc, bitmap, before: SelectObject(dc, HGDIOBJ(bitmap.0)), bits: bits as *mut u32, w, h };

        let rt = tools.d2.CreateDCRenderTarget(&D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: FORMAT,
            dpiX: dpi as f32,
            dpiY: dpi as f32,
            ..Default::default()
        })?;
        rt.BindDC(dc, &RECT { left: 0, top: 0, right: w, bottom: h })?;
        // Coloured edges on letters need a solid background; these windows have none.
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        rt.BeginDraw();
        rt.Clear(Some(&D2D1_COLOR_F::default()));
        rt.SetTransform(&Matrix3x2::translation(MARGIN as f32, MARGIN as f32));
        let drawn = draw(&Painter { tools, rt: rt.clone(), k: dpi as f32 / 96.0 });
        rt.EndDraw(None, None)?;
        drawn?;
        let _ = GdiFlush();
        Ok(made)
    })
}

/// Make one of Dub's own windows, for a `Picture` to give it its place and size. All of them are
/// topmost and have no taskbar button; `ex` and `style` are what only this one is.
pub(crate) unsafe fn window(class: PCWSTR, title: PCWSTR, proc: WNDPROC, ex: WINDOW_EX_STYLE, style: WINDOW_STYLE) -> Result<HWND> {
    let hinst = HINSTANCE(GetModuleHandleW(None)?.0);
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: proc,
        hInstance: hinst,
        hCursor: LoadCursorW(None, IDC_ARROW)?,
        lpszClassName: class,
        ..Default::default()
    };
    RegisterClassExW(&wc);
    CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | ex, class, title, WS_POPUP | style,
        0, 0, 1, 1, None, None, Some(hinst), None)
}

/// Move one of Dub's windows to the screen that `other` is on, or `otherwise`. Gives that screen's
/// place without the taskbar, and its DPI: the window has it only after the move.
pub(crate) unsafe fn move_to_screen_of(other: HWND, otherwise: MONITOR_FROM_FLAGS, hwnd: HWND) -> (RECT, u32) {
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    let _ = GetMonitorInfoW(MonitorFromWindow(other, otherwise), &mut mi);
    let _ = SetWindowPos(hwnd, None, mi.rcWork.left, mi.rcWork.top, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE);
    (mi.rcWork, GetDpiForWindow(hwnd).max(96))
}

/// Handle the messages of this thread's windows until one of them ends it.
pub(crate) unsafe fn message_loop() {
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
        let _ = TranslateMessage(&msg);
        let _ = DispatchMessageW(&msg);
    }
}

/// What stands before the text of the capsule at the top right.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Mark {
    /// Recording: the red dot.
    Recording,
    /// It worked: a green tick.
    Done,
    /// It failed: a red circle.
    Failed,
    /// A plain answer.
    None,
}

/// The capsule of the recording strip and the messages, its right top corner at `right`,`top`.
pub(crate) fn capsule(hwnd: HWND, right: i32, top: i32, dpi: u32, mark: Mark, text: &str) -> Result<()> {
    let lead = match mark {
        Mark::Recording => 10.0 + 8.0,
        Mark::Done | Mark::Failed => 16.0 + 8.0,
        Mark::None => 0.0,
    };
    let words = text_width(text, 14.0, 600)?.ceil().min(420.0 - 28.0 - lead);
    let w = (28.0 + lead + words) as i32;
    let made = picture(w, 36, dpi, |p| {
        p.surface(0.0, 0.0, w as f32, 36.0, 18.0)?;
        match mark {
            Mark::Recording => p.fill(14.0, 13.0, 10.0, 10.0, 5.0, RED)?,
            Mark::Done => p.icon(I_TICK, 14.0, 10.0, 2.0, GREEN)?,
            Mark::Failed => p.icon(I_BAD, 14.0, 10.0, 2.0, RED)?,
            Mark::None => {}
        }
        p.text(text, 14.0 + lead, 0.0, words + 1.0, 36.0, 14.0, 600, TEXT, Align::Left)
    })?;
    let margin = crate::hud::scale(MARGIN, dpi);
    made.show(hwnd, right + margin - made.w, top - margin)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use windows::Win32::UI::HiDpi::{
        SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, GetWindowRect, IsWindowVisible, WS_EX_NOACTIVATE,
    };

    /// A window that is never shown, for the tests of all windows. Until it goes, this thread
    /// measures the screen the way `context` says.
    pub(crate) struct Hidden {
        pub hwnd: HWND,
        before: DPI_AWARENESS_CONTEXT,
    }

    impl Hidden {
        pub(crate) fn new(context: DPI_AWARENESS_CONTEXT) -> Hidden {
            unsafe {
                let before = SetThreadDpiAwarenessContext(context);
                let hwnd = CreateWindowExW(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, windows::core::w!("STATIC"),
                    PCWSTR::null(), WS_POPUP, 0, 0, 1, 1, None, None, None, None).unwrap();
                Hidden { hwnd, before }
            }
        }

        /// Its left, top, width and height; it must still be hidden.
        pub(crate) fn place(&self) -> (i32, i32, i32, i32) {
            let mut r = RECT::default();
            unsafe {
                assert!(!IsWindowVisible(self.hwnd).as_bool(), "a test window came up");
                GetWindowRect(self.hwnd, &mut r).unwrap();
            }
            (r.left, r.top, r.right - r.left, r.bottom - r.top)
        }
    }

    impl Drop for Hidden {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
                SetThreadDpiAwarenessContext(self.before);
            }
        }
    }

    /// The pixel at a point in units.
    fn at(made: &Picture, dpi: u32, x: f32, y: f32) -> u32 {
        let pixel = |v: f32| ((v + MARGIN as f32) * dpi as f32 / 96.0).floor() as i32;
        made.pixels()[(pixel(y) * made.w + pixel(x)) as usize]
    }

    /// Left, top, right and bottom of everything drawn, in units at 96 dpi.
    fn drawn(made: &Picture) -> (i32, i32, i32, i32) {
        let mut all = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for (i, _) in made.pixels().iter().enumerate().filter(|(_, pixel)| **pixel != 0) {
            let (x, y) = (i as i32 % made.w - MARGIN, i as i32 / made.w - MARGIN);
            all = (all.0.min(x), all.1.min(y), all.2.max(x + 1), all.3.max(y + 1));
        }
        all
    }

    #[test]
    fn a_picture_has_room_for_the_shadow_and_is_rounded_up() {
        for (dpi, size) in [(96u32, (750, 160)), (120, (938, 200)), (144, (1125, 240)), (168, (1313, 280))] {
            let made = picture(662, 72, dpi, |p| p.fill(10.0, 20.0, 30.0, 40.0, 0.0, 0x123456)).unwrap();
            assert_eq!((made.w, made.h), size, "{dpi} dpi");
            // Red, green and blue each in their place, solid; nothing next to it.
            assert_eq!(at(&made, dpi, 25.0, 40.0), 0xff123456, "{dpi} dpi");
            assert_eq!(at(&made, dpi, 7.0, 40.0), 0, "{dpi} dpi");
            assert_eq!(at(&made, dpi, 43.0, 40.0), 0, "{dpi} dpi");
        }
    }

    #[test]
    fn the_design_keeps_its_colours() {
        assert_eq!([BG, FILL, RAISED, LINE, WHITE, TEXT, SOFT, OFF, GREEN, RED],
            [0x1c1c1e, 0x2c2c2e, 0x636366, 0x3a3a3c, 0xffffff, 0xf5f5f7, 0xa1a1a6, 0x6c6c70, 0x30d158, 0xff453a]);
    }

    #[test]
    fn a_surface_has_its_shadow_and_edge() {
        let made = picture(200, 100, 96, |p| p.surface(0.0, 0.0, 200.0, 100.0, 18.0)).unwrap();
        // How dark the shadow is, 0 to 255: worked out apart from this code. It lies 12 lower
        // than the surface, so there is more of it below than above.
        for (x, y, dark) in [
            (100, 102, 83), (100, 110, 62), (100, 120, 35), (100, 130, 14), (100, 143, 2),
            (100, -3, 21), (100, -10, 10), (100, -20, 2), (100, -40, 0),
            (-3, 50, 50), (-10, 50, 32), (-20, 50, 12), (-30, 50, 3), (202, 50, 50),
            (-3, -3, 7), (-3, 103, 31),
        ] {
            let pixel = at(&made, 96, x as f32, y as f32);
            assert_eq!(pixel & 0xffffff, 0, "the shadow is black at {x},{y}");
            assert!(((pixel >> 24) as i32 - dark).abs() <= 1, "{} instead of {dark} at {x},{y}", pixel >> 24);
        }
        assert_eq!(at(&made, 96, 0.0, 50.0), 0xff000000 | BG);
        assert_eq!(at(&made, 96, 199.0, 50.0), 0xff000000 | BG);
        // One pixel of light round it: 9 % white.
        let edge = at(&made, 96, -1.0, 50.0) & 0xff;
        assert!((21..=25).contains(&edge), "the edge is {edge}");
    }

    #[test]
    fn every_icon_keeps_its_shape() {
        // Points on the lines and points between them, worked out from the paths by hand: each
        // command, big and small arcs, and both ways round an arc are among them.
        type Points = &'static [(f32, f32)];
        let icons: [(&str, &str, Points, Points); 9] = [
            ("save", I_SAVE, &[(11.0, 18.0), (18.0, 11.0), (11.0, 4.0), (4.0, 6.0), (6.0, 8.0), (11.0, 9.0), (12.25, 11.75)],
                &[(8.0, 12.0), (14.0, 9.0)]),
            ("shot", I_SHOT, &[(3.0, 6.0), (3.59, 3.59), (6.0, 3.0), (18.41, 3.59), (19.0, 6.0), (18.41, 18.41), (16.0, 19.0),
                (6.0, 19.0), (3.59, 18.41), (3.0, 16.0), (11.0, 8.0), (11.0, 14.0), (8.0, 11.0), (14.0, 11.0)],
                &[(11.0, 11.0), (11.0, 3.0), (3.0, 11.0), (19.0, 11.0), (11.0, 19.0)]),
            ("mic", I_MIC, &[(10.0, 2.0), (13.0, 7.0), (10.0, 12.0), (7.0, 7.0), (10.0, 15.5), (10.0, 17.0), (4.0, 9.5), (16.0, 9.5)],
                &[(10.0, 7.0), (10.0, 13.75), (5.5, 7.0)]),
            ("sound", I_SOUND, &[(3.0, 10.0), (4.5, 12.5), (8.0, 14.25), (10.0, 10.0), (8.0, 5.75), (4.5, 7.5), (14.05, 10.0), (17.3, 10.0)],
                &[(7.0, 10.0), (12.0, 10.0), (15.7, 10.0)]),
            ("mute", I_MUTE, &[(3.0, 10.0), (10.0, 10.0), (15.5, 10.0), (13.5, 8.0), (17.5, 8.0), (13.5, 12.0), (17.5, 12.0)],
                &[(7.0, 10.0), (13.5, 10.0), (17.5, 10.0)]),
            ("mix", I_MIX, &[(5.0, 6.0), (16.0, 6.0), (4.0, 14.0), (14.0, 14.0), (12.0, 4.0), (12.0, 8.0), (14.0, 6.0), (8.0, 12.0), (8.0, 16.0)],
                &[(12.0, 6.0), (8.0, 14.0), (10.0, 10.0)]),
            ("gear", I_GEAR, &[(10.0, 5.0), (15.0, 10.0), (10.0, 15.0), (10.0, 8.5), (10.0, 11.5), (10.0, 3.5), (10.0, 16.5),
                (3.5, 10.0), (16.5, 10.0), (14.5, 5.5), (14.5, 14.5), (5.5, 14.5), (5.5, 5.5)],
                &[(10.0, 6.75), (13.25, 10.0), (3.5, 6.5)]),
            ("tick", I_TICK, &[(3.5, 8.5), (5.0, 10.0), (6.5, 11.5), (9.5, 8.0), (12.5, 4.5)], &[(8.0, 5.0), (3.5, 11.5)]),
            ("bad", I_BAD, &[(8.0, 1.5), (14.5, 8.0), (8.0, 14.5), (1.5, 8.0), (8.0, 6.0), (8.0, 11.0)], &[(5.0, 8.0), (11.0, 8.0)]),
        ];
        for (name, path, on, off) in icons {
            // Four pixels to a unit, and not at 0,0: capital letters count from the icon's corner.
            let made = picture(40, 40, 384, |p| p.icon(path, 10.0, 15.0, 1.75, GREEN)).unwrap();
            for &(x, y) in on {
                assert_eq!(at(&made, 384, x + 10.0, y + 15.0), 0xff000000 | GREEN, "{name}: a line at {x},{y}");
            }
            for &(x, y) in off {
                assert_eq!(at(&made, 384, x + 10.0, y + 15.0), 0, "{name}: nothing at {x},{y}");
            }
        }
    }

    #[test]
    fn a_text_stays_in_its_box_on_one_line() {
        let draw = |text: &str, align| {
            picture(200, 80, 96, |p| p.text(text, 20.0, 10.0, 100.0, 60.0, 14.0, 600, WHITE, align)).unwrap()
        };
        let made = draw("Background recording is not running and this never fits", Align::Left);
        let (left, top, right, bottom) = drawn(&made);
        // It fills the box up to the dots, goes no further, and no second line begins.
        assert!((20..24).contains(&left) && right > 100 && right <= 120, "{left} to {right}");
        assert!(bottom - top < 20 && (top + bottom - 80).abs() <= 8, "{top} to {bottom}");
        // Grey edges only: coloured ones need a solid background.
        for pixel in made.pixels() {
            let a = pixel >> 24;
            assert_eq!(pixel & 0xffffff, a * 0x10101);
        }

        let sides = |align| {
            let (left, _, right, _) = drawn(&draw("HHH", align));
            (left, right)
        };
        let (left, centre, right) = (sides(Align::Left), sides(Align::Centre), sides(Align::Right));
        assert!((20..24).contains(&left.0) && (116..=120).contains(&right.1), "{left:?} {right:?}");
        assert!((centre.0 + centre.1 - 140).abs() <= 3, "{centre:?}");
    }

    #[test]
    fn a_clock_does_not_wobble() {
        let width = |text: &str| text_width(text, 14.0, 600).unwrap();
        for time in ["0:00", "3:47", "8:88"] {
            assert!((width(time) - width("1:11")).abs() < 1.0, "{time}"); // A 7 sits a little closer to its neighbour.
        }
        // A space at the end counts.
        assert!(width("Sound ") > width("Sound"));
    }

    #[test]
    fn the_capsule_ends_at_its_corner_and_is_as_wide_as_its_text() {
        let window = Hidden::new(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let long = "a word and ".repeat(40);
        for dpi in [96u32, 120] {
            for (mark, before) in [(Mark::Recording, 18), (Mark::Done, 24), (Mark::Failed, 24), (Mark::None, 0)] {
                for text in ["1:12", long.as_str()] {
                    capsule(window.hwnd, 900, 300, dpi, mark, text).unwrap();
                    // 14 on both sides, the mark, the text; never wider than 420.
                    let units = (28 + before + text_width(text, 14.0, 600).unwrap().ceil() as i32).min(420);
                    let pixels = |units: i32| ((units + 88) * dpi as i32 + 95) / 96;
                    let (w, h) = (pixels(units), pixels(36));
                    let margin = 44 * dpi as i32 / 96;
                    assert_eq!(window.place(), (900 + margin - w, 300 - margin, w, h), "{text:.10} at {dpi} dpi");
                }
            }
        }
    }
}

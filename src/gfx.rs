//! Native GPU renderer for the overlay (Direct3D 11 swap chain + Direct2D).
//!
//! Everything here is created when the overlay opens and dropped when it
//! closes. The Direct2D / Direct3D / DirectWrite DLLs are loaded with
//! LoadLibrary only at that moment, so the idle tray process never has them
//! mapped.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr::{null, null_mut};

use windows::core::{w, Error, Interface, GUID, HRESULT};
use windows_numerics::{Matrix3x2, Vector2};
use windows::Win32::Foundation::{E_FAIL, HWND};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext};
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

type R<T> = windows::core::Result<T>;
pub type Pt = (f32, f32);

// ------------------------------------------------------------------ tuning
// Change these to adjust the look, then rebuild.

/// How strongly the pastel gradient shows over your screen (0 = off, 1 = solid).
pub const MIST_OPACITY: f32 = 0.42;
/// Extra wash from the diagonal base gradient. Keep low so text stays readable.
pub const BASE_OPACITY: f32 = 0.16;
/// Extra darkening of the frozen screen (0 = none).
pub const DIM_OPACITY: f32 = 0.12;
/// Opacity multiplier for the bright "frosted" centre blob (it sits where your content is).
pub const CENTER_MIST_FACTOR: f32 = 0.45;
/// Seconds for the gradient to drift one way (the original CSS used 16).
pub const DRIFT_SECONDS: f32 = 16.0;
/// Seconds for the overlay effects to fade in.
pub const INTRO_SECONDS: f32 = 0.25;

// ------------------------------------------------------------ stroke maths
// Direct ports of the JavaScript: Chaikin smoothing + even resampling.

pub fn smooth(pts: &[Pt], iterations: usize) -> Vec<Pt> {
    if pts.len() < 3 {
        return pts.to_vec();
    }
    let mut result = pts.to_vec();
    for _ in 0..iterations {
        let mut next = Vec::with_capacity(result.len() * 2 + 2);
        next.push(result[0]);
        for i in 0..result.len() - 1 {
            let (p0, p1) = (result[i], result[i + 1]);
            next.push((0.75 * p0.0 + 0.25 * p1.0, 0.75 * p0.1 + 0.25 * p1.1));
            next.push((0.25 * p0.0 + 0.75 * p1.0, 0.25 * p0.1 + 0.75 * p1.1));
        }
        next.push(result[result.len() - 1]);
        result = next;
    }
    result
}

pub fn resample(pts: &[Pt], target: usize) -> Vec<Pt> {
    if pts.len() < 2 || target < 2 {
        return pts.to_vec();
    }
    let mut dists = vec![0.0f32];
    let mut total = 0.0f32;
    for i in 1..pts.len() {
        total += (pts[i].0 - pts[i - 1].0).hypot(pts[i].1 - pts[i - 1].1);
        dists.push(total);
    }
    if total < 1.0 {
        return pts.to_vec();
    }
    let mut out = Vec::with_capacity(target);
    let mut seg = 0usize;
    for i in 0..target {
        let d = (i as f32 / (target - 1) as f32) * total;
        while seg < dists.len() - 2 && dists[seg + 1] < d {
            seg += 1;
        }
        let seg_len = dists[seg + 1] - dists[seg];
        let t = if seg_len > 0.0 { (d - dists[seg]) / seg_len } else { 0.0 };
        out.push((
            pts[seg].0 + (pts[seg + 1].0 - pts[seg].0) * t,
            pts[seg].1 + (pts[seg + 1].1 - pts[seg].1) * t,
        ));
    }
    out
}

/// What is drawn while the mouse is still down.
pub fn live_points(raw: &[Pt]) -> Vec<Pt> {
    let s = smooth(raw, 2);
    let target = 160usize.min(24usize.max(s.len() * 2));
    resample(&s, target)
}

/// What is drawn once the stroke is released.
pub fn final_points(raw: &[Pt]) -> Vec<Pt> {
    resample(&smooth(raw, 3), 180)
}

// ------------------------------------------------------------------ loader

unsafe fn load_fn<T: Copy>(dll: &str, name: &[u8]) -> R<T> {
    let wide: Vec<u16> = dll.encode_utf16().chain(Some(0)).collect();
    let module = LoadLibraryW(wide.as_ptr());
    if module.is_null() {
        return Err(Error::new(E_FAIL, format!("could not load {dll}")));
    }
    match GetProcAddress(module, name.as_ptr()) {
        Some(f) => Ok(std::mem::transmute_copy(&f)),
        None => Err(Error::new(E_FAIL, format!("{dll} is missing a required function"))),
    }
}

type CreateDeviceFn = unsafe extern "system" fn(
    *mut c_void, i32, *mut c_void, u32, *const i32, u32, u32,
    *mut *mut c_void, *mut i32, *mut *mut c_void,
) -> i32;
type CreateFactoryFn =
    unsafe extern "system" fn(i32, *const GUID, *const c_void, *mut *mut c_void) -> i32;
type DWriteFactoryFn = unsafe extern "system" fn(i32, *const GUID, *mut *mut c_void) -> i32;

// ------------------------------------------------------------------- state

struct Radial {
    cx: f32,
    cy: f32,
    circle: bool,
    factor: f32,
    stops: [(f32, [f32; 4]); 3],
}

/// Painted bottom to top, colours copied from the CSS gradient.
fn radials() -> [Radial; 5] {
    [
        Radial { cx: 0.86, cy: 0.90, circle: false, factor: 1.0,
            stops: [(0.0, [140., 230., 188., 0.92]), (0.46, [162., 235., 198., 0.45]), (0.74, [162., 235., 198., 0.0])] },
        Radial { cx: 0.12, cy: 0.92, circle: false, factor: 1.0,
            stops: [(0.0, [126., 214., 214., 0.90]), (0.45, [145., 222., 220., 0.45]), (0.72, [145., 222., 220., 0.0])] },
        Radial { cx: 0.88, cy: 0.12, circle: false, factor: 1.0,
            stops: [(0.0, [235., 138., 134., 0.90]), (0.46, [238., 158., 146., 0.45]), (0.74, [238., 158., 146., 0.0])] },
        Radial { cx: 0.12, cy: 0.10, circle: false, factor: 1.0,
            stops: [(0.0, [154., 179., 232., 0.92]), (0.45, [168., 191., 238., 0.45]), (0.72, [168., 191., 238., 0.0])] },
        Radial { cx: 0.48, cy: 0.50, circle: true, factor: CENTER_MIST_FACTOR,
            stops: [(0.0, [255., 255., 255., 0.88]), (0.36, [245., 247., 252., 0.55]), (0.68, [255., 255., 255., 0.0])] },
    ]
}

pub struct Frame<'a> {
    pub pts: &'a [Pt],
    /// 1.0 while drawing, fades to 0 after release.
    pub glow: f32,
    /// Seconds since the overlay opened.
    pub t: f32,
    pub show_hint: bool,
}

pub struct Gfx {
    // Field order = drop order: drawing objects first, devices last.
    mist: Vec<(ID2D1Brush, f32)>,
    outer: ID2D1LinearGradientBrush,
    core: ID2D1LinearGradientBrush,
    blue: ID2D1SolidColorBrush,
    black: ID2D1SolidColorBrush,
    white: ID2D1SolidColorBrush,
    ink: ID2D1SolidColorBrush,
    blur_a: ID2D1Effect,
    blur_b: ID2D1Effect,
    style: ID2D1StrokeStyle,
    text_fmt: IDWriteTextFormat,
    shot_brush: ID2D1BitmapBrush1,
    shot: ID2D1Bitmap1,
    target: ID2D1Bitmap1,
    dc: ID2D1DeviceContext,
    factory: ID2D1Factory1,
    swap: IDXGISwapChain1,
    d3d_ctx: ID3D11DeviceContext,
    _device: ID3D11Device,
    w: f32,
    h: f32,
    scale: f32,
    hint_cx: f32,
    hint_top: f32,
}

impl Gfx {
    /// `bgra` points at `w*h*4` bytes of the frozen screen (top-down, alpha ignored).
    pub fn new(
        hwnd: *mut c_void,
        w: i32,
        h: i32,
        scale: f32,
        bgra: *const u8,
        hint_cx: f32,
        hint_top: f32,
    ) -> Result<Gfx, String> {
        unsafe { Self::build(hwnd, w, h, scale, bgra, hint_cx, hint_top) }.map_err(|e| e.to_string())
    }

    unsafe fn build(
        hwnd: *mut c_void,
        w: i32,
        h: i32,
        scale: f32,
        bgra: *const u8,
        hint_cx: f32,
        hint_top: f32,
    ) -> R<Gfx> {
        // ---- Direct3D device (hardware, falling back to WARP software) ----
        let create_device: CreateDeviceFn = load_fn("d3d11.dll", b"D3D11CreateDevice\0")?;
        let (mut dev, mut ctx): (*mut c_void, *mut c_void) = (null_mut(), null_mut());
        let mut hr = create_device(null_mut(), 1, null_mut(), 0x20, null(), 0, 7, &mut dev, null_mut(), &mut ctx);
        if hr < 0 {
            hr = create_device(null_mut(), 5, null_mut(), 0x20, null(), 0, 7, &mut dev, null_mut(), &mut ctx);
        }
        HRESULT(hr).ok()?;
        let device = ID3D11Device::from_raw(dev);
        let d3d_ctx = ID3D11DeviceContext::from_raw(ctx);

        // ---- Swap chain on the overlay window ----
        let dxgi_dev: IDXGIDevice = device.cast()?;
        let adapter = dxgi_dev.GetAdapter()?;
        let dxgi_factory: IDXGIFactory2 = adapter.GetParent()?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w as u32,
            Height: h as u32,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        let hwnd = HWND(hwnd);
        let swap = dxgi_factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None::<&IDXGIOutput>)?;
        let _ = dxgi_factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);

        // ---- Direct2D ----
        let create_d2d: CreateFactoryFn = load_fn("d2d1.dll", b"D2D1CreateFactory\0")?;
        let mut fptr: *mut c_void = null_mut();
        HRESULT(create_d2d(0, &ID2D1Factory1::IID, null(), &mut fptr)).ok()?;
        let factory = ID2D1Factory1::from_raw(fptr);
        let d2d_dev = factory.CreateDevice(&dxgi_dev)?;
        let dc = d2d_dev.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
        dc.SetDpi(96.0, 96.0);

        let rgba_ignore = D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE };
        let surface: IDXGISurface = swap.GetBuffer(0)?;
        let target_props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: rgba_ignore,
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS(1 | 2), // TARGET | CANNOT_DRAW
            colorContext: ManuallyDrop::new(None),
        };
        let target = dc.CreateBitmapFromDxgiSurface(&surface, Some(&target_props))?;
        dc.SetTarget(&target);

        // ---- The frozen screenshot lives on the GPU ----
        let shot_props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: rgba_ignore,
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS(0),
            colorContext: ManuallyDrop::new(None),
        };
        let shot = dc.CreateBitmap(
            D2D_SIZE_U { width: w as u32, height: h as u32 },
            Some(bgra as *const c_void),
            (w * 4) as u32,
            &shot_props,
        )?;
        let bb = D2D1_BITMAP_BRUSH_PROPERTIES1 {
            extendModeX: D2D1_EXTEND_MODE_CLAMP,
            extendModeY: D2D1_EXTEND_MODE_CLAMP,
            interpolationMode: D2D1_INTERPOLATION_MODE_LINEAR,
        };
        let shot_brush = dc.CreateBitmapBrush(&shot, Some(&bb), None)?;

        // ---- Brushes ----
        let (wf, hf) = (w as f32, h as f32);
        let mut mist: Vec<(ID2D1Brush, f32)> = Vec::new();

        // Diagonal base (CSS 135deg): line through the centre, length (w+h)*sin45.
        let half = (wf + hf) * 0.707_106_8 * 0.5;
        let dir = 0.707_106_8f32;
        let (cx, cy) = (wf * 0.5, hf * 0.5);
        let base_stops = stops(
            &dc,
            &[(0.0, [181., 198., 232., 1.0]), (0.5, [241., 243., 248., 1.0]), (1.0, [188., 234., 213., 1.0])],
            D2D1_COLOR_INTERPOLATION_MODE_PREMULTIPLIED,
        )?;
        let base = dc.CreateLinearGradientBrush(
            &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: Vector2 { X: cx - dir * half, Y: cy - dir * half },
                endPoint: Vector2 { X: cx + dir * half, Y: cy + dir * half },
            },
            None,
            &base_stops,
        )?;
        mist.push((base.cast()?, BASE_OPACITY / MIST_OPACITY));

        for r in radials() {
            let (px, py) = (r.cx * wf, r.cy * hf);
            let (sx, sy) = (px.max(wf - px), py.max(hf - py));
            let (rx, ry) = if r.circle {
                let rad = sx.hypot(sy);
                (rad, rad)
            } else {
                (sx * std::f32::consts::SQRT_2, sy * std::f32::consts::SQRT_2)
            };
            let st = stops(&dc, &r.stops, D2D1_COLOR_INTERPOLATION_MODE_PREMULTIPLIED)?;
            let brush = dc.CreateRadialGradientBrush(
                &D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                    center: Vector2 { X: px, Y: py },
                    gradientOriginOffset: Vector2 { X: 0.0, Y: 0.0 },
                    radiusX: rx,
                    radiusY: ry,
                },
                None,
                &st,
            )?;
            mist.push((brush.cast()?, r.factor));
        }

        // Glow gradients (canvas interpolates straight alpha, so we do too).
        let outer_stops = stops(
            &dc,
            &[
                (0.0, [66., 133., 244., 0.0]),
                (0.35, [147., 165., 253., 0.48]),
                (0.75, [218., 226., 255., 0.85]),
                (1.0, [255., 255., 255., 0.98]),
            ],
            D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT,
        )?;
        let core_stops = stops(
            &dc,
            &[
                (0.0, [66., 133., 244., 0.0]),
                (0.45, [199., 210., 254., 0.65]),
                (0.85, [255., 255., 255., 0.95]),
                (1.0, [255., 255., 255., 1.0]),
            ],
            D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT,
        )?;
        let zero = Vector2 { X: 0.0, Y: 0.0 };
        let lp = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: zero, endPoint: zero };
        let outer = dc.CreateLinearGradientBrush(&lp, None, &outer_stops)?;
        let core = dc.CreateLinearGradientBrush(&lp, None, &core_stops)?;

        let solid = |r: f32, g: f32, b: f32| -> R<ID2D1SolidColorBrush> {
            dc.CreateSolidColorBrush(&D2D1_COLOR_F { r, g, b, a: 1.0 }, None)
        };
        let blue = solid(66. / 255., 133. / 255., 244. / 255.)?; // #4285F4
        let black = solid(0.0, 0.0, 0.0)?;
        let white = solid(1.0, 1.0, 1.0)?;
        let ink = solid(60. / 255., 60. / 255., 64. / 255.)?;

        // ---- Blur effects (CSS blur(12px) / blur(5px) == std deviation 12 / 5) ----
        let blur = |sigma: f32| -> R<ID2D1Effect> {
            let e = dc.CreateEffect(&CLSID_D2D1GaussianBlur)?;
            e.SetValue(
                D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32,
                D2D1_PROPERTY_TYPE_UNKNOWN,
                &(sigma * scale).to_le_bytes(),
            )?;
            Ok(e)
        };
        let blur_a = blur(12.0)?;
        let blur_b = blur(5.0)?;

        // ---- Round-capped stroke style ----
        let f0: ID2D1Factory = factory.cast()?;
        let style = f0.CreateStrokeStyle(
            &D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                dashCap: D2D1_CAP_STYLE_ROUND,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 10.0,
                dashStyle: D2D1_DASH_STYLE_SOLID,
                dashOffset: 0.0,
            },
            None,
        )?;

        // ---- Text for the hint pill ----
        let dwrite_create: DWriteFactoryFn = load_fn("dwrite.dll", b"DWriteCreateFactory\0")?;
        let mut dptr: *mut c_void = null_mut();
        HRESULT(dwrite_create(0, &IDWriteFactory::IID, &mut dptr)).ok()?;
        let dwrite = IDWriteFactory::from_raw(dptr);
        let text_fmt = dwrite.CreateTextFormat(
            w!("Segoe UI"),
            None::<&IDWriteFontCollection>,
            DWRITE_FONT_WEIGHT_MEDIUM,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            18.0 * scale,
            w!("en-us"),
        )?;
        text_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        text_fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;

        Ok(Gfx {
            mist, outer, core, blue, black, white, ink, blur_a, blur_b, style, text_fmt,
            shot_brush, shot, target, dc, factory, swap, d3d_ctx, _device: device,
            w: wf, h: hf, scale, hint_cx, hint_top,
        })
    }

    unsafe fn path(&self, pts: &[Pt], closed: bool) -> R<ID2D1PathGeometry1> {
        let geo = self.factory.CreatePathGeometry()?;
        let sink = geo.Open()?;
        let v: Vec<Vector2> = pts.iter().map(|p| Vector2 { X: p.0, Y: p.1 }).collect();
        sink.BeginFigure(v[0], if closed { D2D1_FIGURE_BEGIN_FILLED } else { D2D1_FIGURE_BEGIN_HOLLOW });
        sink.AddLines(&v[1..]);
        sink.EndFigure(if closed { D2D1_FIGURE_END_CLOSED } else { D2D1_FIGURE_END_OPEN });
        sink.Close()?;
        Ok(geo)
    }

    /// Records one stroke into a command list so a blur effect can take it as input.
    unsafe fn record(&self, geo: &ID2D1PathGeometry1, brush: &ID2D1LinearGradientBrush, width: f32) -> R<ID2D1CommandList> {
        let list = self.dc.CreateCommandList()?;
        self.dc.SetTarget(&list);
        self.dc.BeginDraw();
        self.dc.DrawGeometry(geo, brush, width, &self.style);
        let end = self.dc.EndDraw(None, None);
        self.dc.SetTarget(&self.target);
        end?;
        list.Close()?;
        Ok(list)
    }

    pub unsafe fn render(&mut self, f: &Frame) -> R<()> {
        let s = self.scale;
        let n = f.pts.len();
        let intro = {
            let x = (f.t / INTRO_SECONDS).clamp(0.0, 1.0);
            x * x * (3.0 - 2.0 * x)
        };

        // 1) Glow layers are recorded first (a command list can't be recorded inside the main draw).
        let mut tail_idx = 0usize;
        let mut lists: Option<(ID2D1CommandList, ID2D1CommandList)> = None;
        if n >= 4 {
            tail_idx = ((n as f32) * 0.62).floor() as usize;
            let tail = Vector2 { X: f.pts[tail_idx].0, Y: f.pts[tail_idx].1 };
            let tip = Vector2 { X: f.pts[n - 1].0, Y: f.pts[n - 1].1 };
            for b in [&self.outer, &self.core] {
                b.SetStartPoint(tail);
                b.SetEndPoint(tip);
                b.SetOpacity(f.glow);
            }
            if f.glow > 0.005 {
                let geo = self.path(&f.pts[tail_idx..], false)?;
                let a = self.record(&geo, &self.outer, 22.0 * s)?;
                let b = self.record(&geo, &self.core, 10.0 * s)?;
                self.blur_a.SetInput(0, &a, true);
                self.blur_b.SetInput(0, &b, true);
                lists = Some((a, b));
            }
        }

        // 2) Main frame.
        let dc = &self.dc;
        let full = D2D_RECT_F { left: 0.0, top: 0.0, right: self.w, bottom: self.h };
        dc.BeginDraw();
        dc.DrawBitmap(&self.shot, None, 1.0, D2D1_INTERPOLATION_MODE_LINEAR, None, None);

        self.black.SetOpacity(DIM_OPACITY * intro);
        dc.FillRectangle(&full, &self.black);

        // Slow ambient drift: gentle scale breathing, ease-in-out, back and forth.
        let phase = (f.t / DRIFT_SECONDS) % 2.0;
        let p = if phase < 1.0 { phase } else { 2.0 - phase };
        let e = p * p * (3.0 - 2.0 * p);
        let sc = 1.0 + 0.03 * e;
        let (cx, cy) = (self.w * 0.5, self.h * 0.5);
        dc.SetTransform(&Matrix3x2 { M11: sc, M12: 0.0, M21: 0.0, M22: sc, M31: cx * (1.0 - sc), M32: cy * (1.0 - sc) });
        for (brush, rel) in &self.mist {
            brush.SetOpacity(MIST_OPACITY * rel * intro);
            dc.FillRectangle(&full, brush);
        }
        dc.SetTransform(&Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: 0.0 });

        // The circled area stays sharp and bright.
        if n >= 3 {
            let poly = self.path(f.pts, true)?;
            dc.FillGeometry(&poly, &self.shot_brush, None::<&ID2D1Brush>);
        }

        // The stroke: blue core, blurred glows, crisp white sheen on the tail.
        if n >= 2 {
            let line = self.path(f.pts, false)?;
            dc.DrawGeometry(&line, &self.blue, 4.2 * s, &self.style);
            if lists.is_some() {
                for fx in [&self.blur_a, &self.blur_b] {
                    let img = fx.GetOutput()?;
                    dc.DrawImage(&img, None, None, D2D1_INTERPOLATION_MODE_LINEAR, D2D1_COMPOSITE_MODE_SOURCE_OVER);
                }
                let tail = self.path(&f.pts[tail_idx..], false)?;
                dc.DrawGeometry(&tail, &self.core, (4.2 + 1.2) * s, &self.style);
            }
        }

        if f.show_hint {
            let (pw, ph) = (520.0 * s, 52.0 * s);
            let rect = D2D_RECT_F {
                left: self.hint_cx - pw / 2.0,
                top: self.hint_top,
                right: self.hint_cx + pw / 2.0,
                bottom: self.hint_top + ph,
            };
            self.white.SetOpacity(0.94 * intro);
            dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect, radiusX: ph / 2.0, radiusY: ph / 2.0 }, &self.white);
            self.ink.SetOpacity(intro);
            let text: Vec<u16> = "Circle anything to search  \u{b7}  Esc to cancel".encode_utf16().collect();
            dc.DrawText(&text, &self.text_fmt, &rect, &self.ink, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        }

        dc.EndDraw(None, None)?;
        drop(lists);
        self.swap.Present(1, DXGI_PRESENT(0)).ok()
    }
}

impl Drop for Gfx {
    fn drop(&mut self) {
        unsafe {
            self.dc.SetTarget(None::<&ID2D1Image>);
            self.d3d_ctx.ClearState();
            self.d3d_ctx.Flush();
        }
    }
}

unsafe fn stops(
    dc: &ID2D1DeviceContext,
    list: &[(f32, [f32; 4])],
    mode: D2D1_COLOR_INTERPOLATION_MODE,
) -> R<ID2D1GradientStopCollection1> {
    let v: Vec<D2D1_GRADIENT_STOP> = list
        .iter()
        .map(|(pos, c)| D2D1_GRADIENT_STOP {
            position: *pos,
            color: D2D1_COLOR_F { r: c[0] / 255.0, g: c[1] / 255.0, b: c[2] / 255.0, a: c[3] },
        })
        .collect();
    dc.CreateGradientStopCollection(
        &v,
        D2D1_COLOR_SPACE_SRGB,
        D2D1_COLOR_SPACE_SRGB,
        D2D1_BUFFER_PRECISION_8BPC_UNORM,
        D2D1_EXTEND_MODE_CLAMP,
        mode,
    )
}

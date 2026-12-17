//! Circle Lens — "Circle to Search" for Windows, powered by Google Lens.
//!
//! Press the hotkey (default Alt+Shift+S) or left-click the tray icon:
//! the screen freezes, you circle/scribble anything with the left OR right
//! mouse button, and the circled area opens in Google Lens in your browser.
//!
//! Options (pass as command-line arguments, e.g. in a Startup shortcut):
//!   --hotkey ctrl+shift+space   change the shortcut (ctrl/alt/shift/win + A-Z, 0-9, F1-F12, space)
//!   --upload litterbox          use Snipping Lens' method (public temp host + uploadbyurl)
//!                               instead of the default direct upload to Google

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("circle-lens only runs on Windows.");
}

#[cfg(windows)]
fn main() {
    win::run();
}

#[cfg(windows)]
mod win {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::System::Com::*;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::HiDpi::*;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    use windows_sys::Win32::UI::Shell::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    const HOTKEY_ID: i32 = 1;
    const WM_TRAY: u32 = WM_APP + 1;
    const MENU_SEARCH: usize = 1;
    const MENU_QUIT: usize = 2;
    const LENS_UPLOAD: &str = "https://lens.google.com/v3/upload";
    const LENS_BY_URL: &str = "https://lens.google.com/uploadbyurl?url=";

    // Google colours as COLORREF (0x00BBGGRR)
    const GOOGLE: [u32; 4] = [0x00F48542, 0x003543EA, 0x0005BCFB, 0x0053A834];

    #[derive(Clone, Copy, PartialEq)]
    enum Upload {
        Direct,
        Litterbox,
    }

    struct Config {
        mods: u32,
        vk: u32,
        label: String,
        upload: Upload,
    }

    struct Capture {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        bgra: Vec<u8>,
        bmp_normal: HBITMAP,
        bmp_dim: HBITMAP,
    }

    struct Overlay {
        hwnd: HWND,
        cap: Capture,
        pts: Vec<POINT>,
        drawing: bool,
    }

    thread_local! {
        static OVERLAY: RefCell<Option<Overlay>> = const { RefCell::new(None) };
        static CONFIG: RefCell<Option<Config>> = const { RefCell::new(None) };
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    // ---------------------------------------------------------------- config

    fn parse_args() -> Config {
        let args: Vec<String> = std::env::args().collect();
        let mut hotkey = "alt+shift+s".to_string();
        let mut upload = Upload::Direct;
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--hotkey" if i + 1 < args.len() => {
                    hotkey = args[i + 1].clone();
                    i += 1;
                }
                "--upload" if i + 1 < args.len() => {
                    if args[i + 1].eq_ignore_ascii_case("litterbox") {
                        upload = Upload::Litterbox;
                    }
                    i += 1;
                }
                _ => {}
            }
            i += 1;
        }
        let (mods, vk) = parse_hotkey(&hotkey).unwrap_or((MOD_ALT | MOD_SHIFT, 'S' as u32));
        Config {
            mods,
            vk,
            label: hotkey,
            upload,
        }
    }

    fn parse_hotkey(s: &str) -> Option<(u32, u32)> {
        let mut mods = MOD_NOREPEAT;
        let mut vk = None;
        for part in s.to_ascii_lowercase().split('+').map(str::trim) {
            match part {
                "ctrl" | "control" => mods |= MOD_CONTROL,
                "alt" => mods |= MOD_ALT,
                "shift" => mods |= MOD_SHIFT,
                "win" => mods |= MOD_WIN,
                "space" => vk = Some(0x20),
                p if p.len() == 1 && p.chars().all(|c| c.is_ascii_alphanumeric()) => {
                    vk = Some(p.to_ascii_uppercase().as_bytes()[0] as u32)
                }
                p if p.starts_with('f') => {
                    let n: u32 = p[1..].parse().ok()?;
                    if !(1..=24).contains(&n) {
                        return None;
                    }
                    vk = Some(0x70 + n - 1)
                }
                _ => return None,
            }
        }
        Some((mods, vk?))
    }

    // ---------------------------------------------------------------- main loop

    pub fn run() {
        unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            CoInitializeEx(
                null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as _,
            );
        }
        let cfg = parse_args();
        let (mods, vk, label) = (cfg.mods, cfg.vk, cfg.label.clone());
        CONFIG.with(|c| *c.borrow_mut() = Some(cfg));

        unsafe {
            let hinst = GetModuleHandleW(null());

            let host_class = wide("CircleLensHost");
            let mut wc: WNDCLASSW = zeroed();
            wc.lpfnWndProc = Some(host_proc);
            wc.hInstance = hinst;
            wc.lpszClassName = host_class.as_ptr();
            RegisterClassW(&wc);

            let ov_class = wide("CircleLensOverlay");
            let mut wc: WNDCLASSW = zeroed();
            wc.lpfnWndProc = Some(overlay_proc);
            wc.hInstance = hinst;
            wc.hCursor = LoadCursorW(null_mut(), IDC_CROSS);
            wc.lpszClassName = ov_class.as_ptr();
            RegisterClassW(&wc);

            let title = wide("Circle Lens");
            let host = CreateWindowExW(
                0,
                host_class.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                hinst,
                null(),
            );

            if RegisterHotKey(host, HOTKEY_ID, mods, vk) == 0 {
                let msg = wide(&format!(
                    "The shortcut \"{label}\" is already used by another app.\n\
                     Start Circle Lens with e.g. --hotkey ctrl+shift+space"
                ));
                MessageBoxW(null_mut(), msg.as_ptr(), title.as_ptr(), MB_ICONWARNING);
            }

            add_tray_icon(host, &label);

            let mut msg: MSG = zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let mut nid: NOTIFYICONDATAW = zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = host;
            nid.uID = 1;
            Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }

    unsafe fn add_tray_icon(host: HWND, label: &str) {
        let mut nid: NOTIFYICONDATAW = zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = host;
        nid.uID = 1;
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
        let tip: Vec<u16> = format!("Circle Lens — {label}")
            .encode_utf16()
            .take(127)
            .collect();
        nid.szTip[..tip.len()].copy_from_slice(&tip);
        Shell_NotifyIconW(NIM_ADD, &nid);
    }

    unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_HOTKEY if wp as i32 == HOTKEY_ID => {
                open_overlay();
                0
            }
            WM_TRAY => {
                match lp as u32 {
                    WM_LBUTTONUP => open_overlay(),
                    WM_RBUTTONUP => {
                        let menu = CreatePopupMenu();
                        let s = wide("Circle to search");
                        let q = wide("Quit");
                        AppendMenuW(menu, MF_STRING, MENU_SEARCH, s.as_ptr());
                        AppendMenuW(menu, MF_STRING, MENU_QUIT, q.as_ptr());
                        let mut pt: POINT = zeroed();
                        GetCursorPos(&mut pt);
                        SetForegroundWindow(hwnd);
                        let cmd = TrackPopupMenu(
                            menu,
                            TPM_RETURNCMD | TPM_RIGHTBUTTON,
                            pt.x,
                            pt.y,
                            0,
                            hwnd,
                            null(),
                        );
                        DestroyMenu(menu);
                        match cmd as usize {
                            MENU_SEARCH => open_overlay(),
                            MENU_QUIT => PostQuitMessage(0),
                            _ => {}
                        }
                    }
                    _ => {}
                }
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }

    // ---------------------------------------------------------------- capture

    unsafe fn make_dib(hdc: HDC, w: i32, h: i32) -> (HBITMAP, *mut u8) {
        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h; // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut c_void = null_mut();
        let bmp = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        (bmp, bits as *mut u8)
    }

    unsafe fn capture_screen() -> Capture {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let len = (w * h * 4) as usize;

        let screen = GetDC(null_mut());
        let mem = CreateCompatibleDC(screen);

        let (bmp_normal, bits) = make_dib(screen, w, h);
        let old = SelectObject(mem, bmp_normal);
        BitBlt(mem, 0, 0, w, h, screen, x, y, SRCCOPY | CAPTUREBLT);
        SelectObject(mem, old);
        GdiFlush();
        let bgra = std::slice::from_raw_parts(bits, len).to_vec();

        // Dimmed copy with a soft blue→pink wash (the "frozen" look).
        let (bmp_dim, dbits) = make_dib(screen, w, h);
        let dim = std::slice::from_raw_parts_mut(dbits, len);
        for row in 0..h as usize {
            let off = row * w as usize * 4;
            for col in 0..w as usize {
                let t = col as u32 * 255 / w.max(1) as u32; // 0..255 left→right
                let tint = [255 - t / 3, 210, 170 + t / 3]; // B, G, R
                let i = off + col * 4;
                for c in 0..3 {
                    dim[i + c] = ((bgra[i + c] as u32 * 150 + tint[c] * 60) / 255) as u8;
                }
                dim[i + 3] = 255;
            }
        }

        DeleteDC(mem);
        ReleaseDC(null_mut(), screen);
        Capture {
            x,
            y,
            w,
            h,
            bgra,
            bmp_normal,
            bmp_dim,
        }
    }

    // ---------------------------------------------------------------- overlay

    fn open_overlay() {
        if OVERLAY.with(|o| o.borrow().is_some()) {
            return;
        }
        unsafe {
            let cap = capture_screen();
            let class = wide("CircleLensOverlay");
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class.as_ptr(),
                null(),
                WS_POPUP,
                cap.x,
                cap.y,
                cap.w,
                cap.h,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            OVERLAY.with(|o| {
                *o.borrow_mut() = Some(Overlay {
                    hwnd,
                    cap,
                    pts: Vec::new(),
                    drawing: false,
                })
            });
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
            SetFocus(hwnd);
        }
    }

    fn close_overlay() -> Option<Overlay> {
        let ov = OVERLAY.with(|o| o.borrow_mut().take())?;
        unsafe {
            DestroyWindow(ov.hwnd);
            DeleteObject(ov.cap.bmp_normal);
            DeleteObject(ov.cap.bmp_dim);
        }
        Some(ov)
    }

    fn bbox(pts: &[POINT], pad: i32, w: i32, h: i32) -> RECT {
        let mut r = RECT {
            left: i32::MAX,
            top: i32::MAX,
            right: i32::MIN,
            bottom: i32::MIN,
        };
        for p in pts {
            r.left = r.left.min(p.x);
            r.top = r.top.min(p.y);
            r.right = r.right.max(p.x);
            r.bottom = r.bottom.max(p.y);
        }
        RECT {
            left: (r.left - pad).max(0),
            top: (r.top - pad).max(0),
            right: (r.right + pad).min(w),
            bottom: (r.bottom + pad).min(h),
        }
    }

    fn lparam_point(lp: LPARAM) -> POINT {
        POINT {
            x: (lp & 0xFFFF) as i16 as i32,
            y: ((lp >> 16) & 0xFFFF) as i16 as i32,
        }
    }

    unsafe extern "system" fn overlay_proc(
        hwnd: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                paint(hwnd);
                0
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
                OVERLAY.with(|o| {
                    if let Some(ov) = o.borrow_mut().as_mut() {
                        ov.pts.clear();
                        ov.pts.push(lparam_point(lp));
                        ov.drawing = true;
                    }
                });
                SetCapture(hwnd);
                0
            }
            WM_MOUSEMOVE => {
                let drawing = OVERLAY.with(|o| {
                    let mut b = o.borrow_mut();
                    match b.as_mut() {
                        Some(ov) if ov.drawing => {
                            ov.pts.push(lparam_point(lp));
                            true
                        }
                        _ => false,
                    }
                });
                if drawing {
                    InvalidateRect(hwnd, null(), 0);
                }
                0
            }
            WM_LBUTTONUP | WM_RBUTTONUP => {
                let done = OVERLAY.with(|o| {
                    let mut b = o.borrow_mut();
                    let ov = b.as_mut()?;
                    ov.drawing = false;
                    let r = bbox(&ov.pts, 0, ov.cap.w, ov.cap.h);
                    // Ignore taps / tiny strokes – keep the overlay open.
                    Some(r.right - r.left > 12 && r.bottom - r.top > 12)
                });
                ReleaseCapture();
                if done == Some(true) {
                    if let Some(ov) = close_overlay() {
                        search(ov);
                    }
                } else {
                    InvalidateRect(hwnd, null(), 0);
                }
                0
            }
            WM_KEYDOWN if wp as u16 == VK_ESCAPE => {
                close_overlay();
                0
            }
            WM_KILLFOCUS => {
                // Alt-Tab away / another window took over → cancel.
                close_overlay();
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }

    unsafe fn paint(hwnd: HWND) {
        let mut ps: PAINTSTRUCT = zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        OVERLAY.with(|o| {
            let b = o.borrow();
            let Some(ov) = b.as_ref() else { return };
            let (w, h) = (ov.cap.w, ov.cap.h);

            // Double buffer to avoid flicker.
            let back = CreateCompatibleDC(hdc);
            let back_bmp = CreateCompatibleBitmap(hdc, w, h);
            let old_back = SelectObject(back, back_bmp);
            let src = CreateCompatibleDC(hdc);

            let old_src = SelectObject(src, ov.cap.bmp_dim);
            BitBlt(back, 0, 0, w, h, src, 0, 0, SRCCOPY);

            if ov.pts.len() > 1 {
                // Show the selected area at full brightness.
                let r = bbox(&ov.pts, 8, w, h);
                SelectObject(src, ov.cap.bmp_normal);
                BitBlt(
                    back,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    src,
                    r.left,
                    r.top,
                    SRCCOPY,
                );

                // Glow pass, then Google-coloured stroke.
                let glow = CreatePen(PS_SOLID, 16, 0x00FFFFFF);
                let old_pen = SelectObject(back, glow);
                draw_polyline(back, &ov.pts);
                SelectObject(back, old_pen);
                DeleteObject(glow);

                for (seg, chunk) in ov.pts.windows(2).enumerate() {
                    let pen = CreatePen(PS_SOLID, 7, GOOGLE[(seg / 12) % 4]);
                    let old = SelectObject(back, pen);
                    MoveToEx(back, chunk[0].x, chunk[0].y, null_mut());
                    LineTo(back, chunk[1].x, chunk[1].y);
                    SelectObject(back, old);
                    DeleteObject(pen);
                }
            } else {
                draw_hint(back, ov.cap.x, ov.cap.y);
            }

            BitBlt(hdc, 0, 0, w, h, back, 0, 0, SRCCOPY);

            SelectObject(src, old_src);
            DeleteDC(src);
            SelectObject(back, old_back);
            DeleteObject(back_bmp);
            DeleteDC(back);
        });
        EndPaint(hwnd, &ps);
    }

    unsafe fn draw_polyline(hdc: HDC, pts: &[POINT]) {
        Polyline(hdc, pts.as_ptr(), pts.len() as i32);
    }

    /// White pill with instructions, centred at the top of the primary monitor.
    unsafe fn draw_hint(hdc: HDC, vx: i32, vy: i32) {
        let cx = -vx + GetSystemMetrics(SM_CXSCREEN) / 2;
        let top = -vy + 28;
        let mut r = RECT {
            left: cx - 260,
            top,
            right: cx + 260,
            bottom: top + 52,
        };

        let brush = CreateSolidBrush(0x00FFFFFF);
        let old_brush = SelectObject(hdc, brush);
        let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
        RoundRect(hdc, r.left, r.top, r.right, r.bottom, 52, 52);
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
        DeleteObject(brush);

        let mut lf: LOGFONTW = zeroed();
        lf.lfHeight = -22;
        lf.lfWeight = 500;
        lf.lfQuality = CLEARTYPE_QUALITY as _;
        let face = wide("Segoe UI");
        lf.lfFaceName[..face.len()].copy_from_slice(&face);
        let font = CreateFontIndirectW(&lf);
        let old_font = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT as _);
        SetTextColor(hdc, 0x00403C3C);
        let text = wide("Circle anything to search  ·  Esc to cancel");
        DrawTextW(
            hdc,
            text.as_ptr(),
            -1,
            &mut r,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        SelectObject(hdc, old_font);
        DeleteObject(font);
    }

    // ---------------------------------------------------------------- search

    fn search(ov: Overlay) {
        let r = bbox(&ov.pts, 8, ov.cap.w, ov.cap.h);
        let png = crop_png(&ov.cap, r);
        let upload = CONFIG
            .with(|c| c.borrow().as_ref().map(|c| c.upload))
            .unwrap_or(Upload::Direct);
        match upload {
            Upload::Direct => match direct_upload_page(&png) {
                Ok(path) => open(&path),
                Err(e) => error_box(&format!("Could not prepare Lens search: {e}")),
            },
            Upload::Litterbox => {
                // Network call off the UI thread so the overlay closes instantly.
                std::thread::spawn(move || unsafe {
                    CoInitializeEx(
                        null(),
                        (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as _,
                    );
                    match litterbox_upload(&png) {
                        Ok(url) => open(&format!("{LENS_BY_URL}{}", url_encode(&url))),
                        Err(e) => error_box(&format!("Upload failed: {e}")),
                    }
                });
            }
        }
    }

    fn crop_png(cap: &Capture, r: RECT) -> Vec<u8> {
        let (cw, ch) = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
        let mut rgba = Vec::with_capacity((cw * ch * 4) as usize);
        for y in r.top..r.bottom {
            let row = (y * cap.w) as usize * 4;
            for x in r.left..r.right {
                let i = row + x as usize * 4;
                rgba.extend_from_slice(&[cap.bgra[i + 2], cap.bgra[i + 1], cap.bgra[i], 255]);
            }
        }
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, cw, ch);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_compression(png::Compression::Fast);
            let mut writer = enc.write_header().expect("png header");
            writer.write_image_data(&rgba).expect("png data");
        }
        out
    }

    /// Writes a tiny local page that POSTs the image straight to Google Lens
    /// (the same multipart upload lens.google.com uses). No third-party host,
    /// no waiting for an upload before the browser opens.
    fn direct_upload_page(png: &[u8]) -> std::io::Result<String> {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(png);
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let html = format!(
            r#"<!doctype html><meta charset="utf-8"><title>Searching with Google Lens…</title>
<body style="font:16px Segoe UI,sans-serif;display:grid;place-items:center;height:90vh;color:#555">Opening Google Lens…
<form id="f" method="POST" enctype="multipart/form-data" action="{LENS_UPLOAD}?st={ms}">
<input type="file" name="encoded_image" id="i" hidden></form>
<script>
const b=atob("{b64}"),u=new Uint8Array(b.length);for(let k=0;k<b.length;k++)u[k]=b.charCodeAt(k);
const d=new DataTransfer();d.items.add(new File([u],"circle.png",{{type:"image/png"}}));
document.getElementById("i").files=d.files;document.getElementById("f").submit();
</script>"#
        );
        let path = std::env::temp_dir().join("circle-lens.html");
        std::fs::write(&path, html)?;
        Ok(path.to_string_lossy().into_owned())
    }

    /// Same as Snipping Lens: anonymous 1-hour upload to litterbox.catbox.moe.
    fn litterbox_upload(png: &[u8]) -> Result<String, String> {
        let boundary = "----circlelens7f3a9c";
        let mut body = Vec::with_capacity(png.len() + 512);
        for (name, value) in [("reqtype", "fileupload"), ("time", "1h")] {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes(),
            );
        }
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"fileToUpload\"; filename=\"snip.png\"\r\nContent-Type: image/png\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(png);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let mut last = String::new();
        for attempt in 0..3 {
            match ureq::post("https://litterbox.catbox.moe/resources/internals/api.php")
                .set(
                    "Content-Type",
                    &format!("multipart/form-data; boundary={boundary}"),
                )
                .timeout(std::time::Duration::from_secs(60))
                .send_bytes(&body)
            {
                Ok(resp) => {
                    let url = resp
                        .into_string()
                        .map_err(|e| e.to_string())?
                        .trim()
                        .to_string();
                    return if url.starts_with("https://") {
                        Ok(url)
                    } else {
                        Err(url)
                    };
                }
                Err(e) => last = e.to_string(),
            }
            std::thread::sleep(std::time::Duration::from_millis(500 << attempt));
        }
        Err(last)
    }

    fn url_encode(s: &str) -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect()
    }

    fn open(target: &str) {
        let verb = wide("open");
        let t = wide(target);
        unsafe {
            ShellExecuteW(
                null_mut(),
                verb.as_ptr(),
                t.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            );
        }
    }

    fn error_box(text: &str) {
        let t = wide(text);
        let c = wide("Circle Lens");
        unsafe {
            MessageBoxW(null_mut(), t.as_ptr(), c.as_ptr(), MB_ICONERROR);
        }
    }
}

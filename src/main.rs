//! Circle Lens — "Circle to Search" for Windows, powered by Google Lens.
//!
//! Press the hotkey (default Alt+Shift+S) or left-click the tray icon:
//! the screen freezes, you circle anything with the left OR right mouse
//! button, and the circled area opens in Google Lens in your browser.
//!
//! Options (pass as command-line arguments, e.g. in a Startup shortcut):
//!   --hotkey ctrl+shift+space   change the shortcut (ctrl/alt/shift/win + A-Z, 0-9, F1-F24, space)
//!   --upload litterbox          use Snipping Lens' method (public temp host + uploadbyurl)
//!                               instead of the default direct upload to Google
//!
//! The overlay is drawn natively with Direct2D (see gfx.rs). Nothing graphical
//! is loaded until the overlay opens, so the idle tray process stays tiny.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod gfx;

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
    use std::time::Instant;

    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::System::Com::*;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    use windows_sys::Win32::UI::HiDpi::*;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
    use windows_sys::Win32::UI::Shell::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    use crate::gfx::{self, Frame, Gfx, Pt};

    const HOTKEY_ID: i32 = 1;
    const WM_TRAY: u32 = WM_APP + 1;
    const MENU_SEARCH: usize = 1;
    const MENU_QUIT: usize = 2;
    const LENS_UPLOAD: &str = "https://lens.google.com/v3/upload";
    const LENS_BY_URL: &str = "https://lens.google.com/uploadbyurl?url=";
    const FRAME_TIMER: usize = 1;
    /// The glow fades over 0.18 s; hold a moment longer so you see it finish.
    const GLOW_FADE: f32 = 0.18;
    const HOLD_AFTER_RELEASE: f32 = 0.34;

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

    /// The frozen screen. One CPU copy (needed to crop the search image); the
    /// GPU gets its own copy inside `Gfx`.
    struct Capture {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        bmp: HBITMAP,
        bits: *mut u8,
    }

    impl Capture {
        fn pixels(&self) -> &[u8] {
            unsafe { std::slice::from_raw_parts(self.bits, (self.w * self.h * 4) as usize) }
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            unsafe {
                DeleteObject(self.bmp);
            }
        }
    }

    struct Overlay {
        gfx: Option<Gfx>, // first field: released before the screenshot memory
        hwnd: HWND,
        cap: Capture,
        raw: Vec<Pt>,
        live: Vec<Pt>,
        drawing: bool,
        released: Option<Instant>,
        opened: Instant,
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
        let (mods, vk) = parse_hotkey(&hotkey).unwrap_or((MOD_ALT | MOD_SHIFT | MOD_NOREPEAT, 'S' as u32));
        Config { mods, vk, label: hotkey, upload }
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
            CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as _);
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
                0, host_class.as_ptr(), title.as_ptr(), 0,
                0, 0, 0, 0, null_mut(), null_mut(), hinst, null(),
            );

            if RegisterHotKey(host, HOTKEY_ID, mods, vk) == 0 {
                let msg = wide(&format!(
                    "The shortcut \"{label}\" is already used by another app.\n\
                     Start Circle Lens with e.g. --hotkey ctrl+shift+space"
                ));
                MessageBoxW(null_mut(), msg.as_ptr(), title.as_ptr(), MB_ICONWARNING);
            }

            add_tray_icon(host, &label);
            trim_memory();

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

    /// Ask Windows to drop pages this process isn't using. Task Manager shows
    /// the working set, so this brings it back down after the overlay closes.
    fn trim_memory() {
        unsafe {
            K32EmptyWorkingSet(GetCurrentProcess());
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
        let tip: Vec<u16> = format!("Circle Lens \u{2014} {label}").encode_utf16().take(127).collect();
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
                            menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, null(),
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

    unsafe fn capture_screen() -> Option<Capture> {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);

        let screen = GetDC(null_mut());
        let mem = CreateCompatibleDC(screen);
        let (bmp, bits) = make_dib(screen, w, h);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(mem);
            ReleaseDC(null_mut(), screen);
            return None;
        }
        let old = SelectObject(mem, bmp);
        BitBlt(mem, 0, 0, w, h, screen, x, y, SRCCOPY | CAPTUREBLT);
        SelectObject(mem, old);
        GdiFlush();
        DeleteDC(mem);
        ReleaseDC(null_mut(), screen);
        Some(Capture { x, y, w, h, bmp, bits })
    }

    // ---------------------------------------------------------------- overlay

    fn open_overlay() {
        let busy = OVERLAY.with(|o| o.try_borrow().map(|b| b.is_some()).unwrap_or(true));
        if busy {
            return;
        }
        unsafe {
            // Grab the screen first, before any graphics setup, so the frozen
            // image is exactly what you saw when you pressed the hotkey.
            let Some(cap) = capture_screen() else { return };
            let class = wide("CircleLensOverlay");
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class.as_ptr(), null(), WS_POPUP,
                cap.x, cap.y, cap.w, cap.h,
                null_mut(), null_mut(), GetModuleHandleW(null()), null(),
            );
            if hwnd.is_null() {
                return;
            }
            let scale = (GetDpiForWindow(hwnd).max(96) as f32) / 96.0;
            let hint_cx = (-cap.x + GetSystemMetrics(SM_CXSCREEN) / 2) as f32;
            let hint_top = (-cap.y) as f32 + 28.0 * scale;

            let gfx = match Gfx::new(hwnd as *mut c_void, cap.w, cap.h, scale, cap.bits, hint_cx, hint_top) {
                Ok(g) => g,
                Err(e) => {
                    DestroyWindow(hwnd);
                    error_box(&format!("Could not start the graphics overlay:\n{e}"));
                    return;
                }
            };

            OVERLAY.with(|o| {
                *o.borrow_mut() = Some(Overlay {
                    gfx: Some(gfx),
                    hwnd,
                    cap,
                    raw: Vec::new(),
                    live: Vec::new(),
                    drawing: false,
                    released: None,
                    opened: Instant::now(),
                })
            });
            tick(); // first frame before the window appears
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
            SetFocus(hwnd);
            SetTimer(hwnd, FRAME_TIMER, 8, None);
        }
    }

    /// Closes the overlay and hands back what's needed to search.
    fn close_overlay() -> Option<Overlay> {
        let mut ov = OVERLAY.with(|o| o.try_borrow_mut().ok().and_then(|mut b| b.take()))?;
        unsafe {
            KillTimer(ov.hwnd, FRAME_TIMER);
            ov.gfx = None; // release swap chain + GPU resources
            DestroyWindow(ov.hwnd);
        }
        Some(ov)
    }

    fn finish(do_search: bool) {
        if let Some(ov) = close_overlay() {
            if do_search {
                search(ov);
            }
            // else: dropped here, screenshot memory freed
        }
        trim_memory();
    }

    /// Renders one frame. Returns true when the overlay should now run the search.
    fn tick() -> bool {
        OVERLAY.with(|o| {
            let Ok(mut b) = o.try_borrow_mut() else { return false };
            let Some(ov) = b.as_mut() else { return false };
            let Overlay { gfx, live, raw, drawing, released, opened, .. } = ov;
            let t = opened.elapsed().as_secs_f32();
            let (glow, done) = match released {
                Some(r) => {
                    let e = r.elapsed().as_secs_f32();
                    ((1.0 - e / GLOW_FADE).max(0.0), e >= HOLD_AFTER_RELEASE)
                }
                None => (1.0, false),
            };
            if let Some(g) = gfx.as_mut() {
                let frame = Frame { pts: live, glow, t, show_hint: raw.len() < 2 && !*drawing };
                let _ = unsafe { g.render(&frame) };
            }
            done
        })
    }

    fn bbox(pts: &[Pt], pad: f32, w: i32, h: i32) -> RECT {
        let (mut l, mut t, mut r, mut b) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in pts {
            l = l.min(p.0);
            t = t.min(p.1);
            r = r.max(p.0);
            b = b.max(p.1);
        }
        RECT {
            left: ((l - pad).floor() as i32).max(0),
            top: ((t - pad).floor() as i32).max(0),
            right: ((r + pad).ceil() as i32).min(w),
            bottom: ((b + pad).ceil() as i32).min(h),
        }
    }

    fn lparam_point(lp: LPARAM) -> Pt {
        ((lp & 0xFFFF) as i16 as f32, ((lp >> 16) & 0xFFFF) as i16 as f32)
    }

    unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                ValidateRect(hwnd, null());
                0
            }
            WM_TIMER if wp == FRAME_TIMER => {
                if tick() {
                    finish(true);
                }
                0
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
                let started = OVERLAY.with(|o| {
                    let Ok(mut b) = o.try_borrow_mut() else { return false };
                    match b.as_mut() {
                        Some(ov) if ov.released.is_none() => {
                            ov.raw.clear();
                            ov.live.clear();
                            ov.raw.push(lparam_point(lp));
                            ov.drawing = true;
                            true
                        }
                        _ => false,
                    }
                });
                if started {
                    SetCapture(hwnd);
                }
                0
            }
            WM_MOUSEMOVE => {
                OVERLAY.with(|o| {
                    let Ok(mut b) = o.try_borrow_mut() else { return };
                    if let Some(ov) = b.as_mut() {
                        if ov.drawing {
                            let p = lparam_point(lp);
                            let last = *ov.raw.last().unwrap();
                            if (p.0 - last.0).hypot(p.1 - last.1) >= 2.2 {
                                ov.raw.push(p);
                                ov.live = gfx::live_points(&ov.raw);
                            }
                        }
                    }
                });
                0
            }
            WM_LBUTTONUP | WM_RBUTTONUP => {
                let was_drawing = OVERLAY.with(|o| {
                    let Ok(mut b) = o.try_borrow_mut() else { return false };
                    let Some(ov) = b.as_mut() else { return false };
                    if !ov.drawing {
                        return false;
                    }
                    ov.drawing = false;
                    let r = bbox(&ov.raw, 0.0, ov.cap.w, ov.cap.h);
                    if ov.raw.len() >= 2 && r.right - r.left > 12 && r.bottom - r.top > 12 {
                        ov.live = gfx::final_points(&ov.raw);
                        ov.released = Some(Instant::now());
                    } else {
                        // A tap or tiny scribble: keep the overlay open.
                        ov.raw.clear();
                        ov.live.clear();
                    }
                    true
                });
                if was_drawing {
                    ReleaseCapture();
                }
                0
            }
            WM_KEYDOWN if wp as u16 == VK_ESCAPE => {
                finish(false);
                0
            }
            WM_KILLFOCUS => {
                // Alt-Tab away / another window took over -> cancel.
                finish(false);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }

    // ---------------------------------------------------------------- search

    fn search(ov: Overlay) {
        let r = bbox(&ov.raw, 8.0, ov.cap.w, ov.cap.h);
        let png = crop_png(&ov.cap, r);
        drop(ov); // free the screenshot before any network work
        let upload = CONFIG.with(|c| c.borrow().as_ref().map(|c| c.upload)).unwrap_or(Upload::Direct);
        match upload {
            Upload::Direct => match direct_upload_page(&png) {
                Ok(path) => open(&path),
                Err(e) => error_box(&format!("Could not prepare Lens search: {e}")),
            },
            Upload::Litterbox => {
                // Network call off the UI thread so the overlay closes instantly.
                std::thread::spawn(move || unsafe {
                    CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as _);
                    match litterbox_upload(&png) {
                        Ok(url) => open(&format!("{LENS_BY_URL}{}", url_encode(&url))),
                        Err(e) => error_box(&format!("Upload failed: {e}")),
                    }
                });
            }
        }
    }

    fn crop_png(cap: &Capture, r: RECT) -> Vec<u8> {
        let px = cap.pixels();
        let (cw, ch) = ((r.right - r.left).max(1) as u32, (r.bottom - r.top).max(1) as u32);
        let mut rgba = Vec::with_capacity((cw * ch * 4) as usize);
        for y in r.top..r.top + ch as i32 {
            let row = (y * cap.w) as usize * 4;
            for x in r.left..r.left + cw as i32 {
                let i = row + x as usize * 4;
                rgba.extend_from_slice(&[px[i + 2], px[i + 1], px[i], 255]);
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
                .set("Content-Type", &format!("multipart/form-data; boundary={boundary}"))
                .timeout(std::time::Duration::from_secs(60))
                .send_bytes(&body)
            {
                Ok(resp) => {
                    let url = resp.into_string().map_err(|e| e.to_string())?.trim().to_string();
                    return if url.starts_with("https://") { Ok(url) } else { Err(url) };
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
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect()
    }

    fn open(target: &str) {
        let verb = wide("open");
        let t = wide(target);
        unsafe {
            ShellExecuteW(null_mut(), verb.as_ptr(), t.as_ptr(), null(), null(), SW_SHOWNORMAL);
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

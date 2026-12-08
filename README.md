# Circle Lens

Circle to Search for Windows, written in Rust. It sends what you circle straight to Google Lens.
The overlay is drawn natively on the GPU with Direct2D: no browser engine, no web view.

## Use
1. Run `circle-lens.exe`. It sits in the system tray.
2. Press **Alt+Shift+S**, or left-click the tray icon. The screen freezes with a soft pastel mist over it.
3. Circle anything with the **left or right** mouse button. The stroke has a blue core and a white glowing tail, and the circled area stays sharp.
4. Release. The glow fades and Google Lens opens in your browser. **Esc** cancels.

## Options
```
circle-lens.exe --hotkey ctrl+shift+space     # ctrl/alt/shift/win + A-Z, 0-9, F1-F24, space
circle-lens.exe --upload litterbox            # Snipping Lens method (see below)
```
**Start with Windows:** press Win+R, type `shell:startup`, and put a shortcut to the exe there. Add any options to the shortcut's Target field.

## Build from GitHub (no Rust needed)
1. Push this folder to a branch of a GitHub repo.
2. Open the **Actions** tab, choose **build**, click **Run workflow**, and pick your branch.
3. When it finishes (a few minutes), open the run and download **circle-lens** under Artifacts.

## Build locally
Install Rust from rustup.rs, then run `cargo build --release`. The exe ends up at `target\release\circle-lens.exe`.

## Tuning the look
The knobs are at the top of `src/gfx.rs`:
- `MIST_OPACITY`: how strongly the pastel gradient shows (default 0.42)
- `BASE_OPACITY`: the diagonal base wash (0.16)
- `CENTER_MIST_FACTOR`: the bright frosted blob in the middle (0.45; lower it if the middle of the screen looks washed out)
- `DIM_OPACITY`: extra darkening (0.12)
- `DRIFT_SECONDS`, `INTRO_SECONDS`: animation speeds

Stroke width, glow blur sizes (12 and 5), colours and gradient stops are in the same file, copied from the original circle code.

## Memory
At idle only a hidden window, the hotkey and the tray icon exist. The Direct2D, Direct3D and DirectWrite libraries are loaded when the overlay opens. When it closes, the GPU objects and the screenshot are released and Windows is asked to trim the working set. While the overlay is open, expect roughly 40-70 MB at 1080p.

## How the image reaches Google
- **Default (direct):** Circle Lens writes a small page to `%TEMP%\circle-lens.html`. Your browser opens it, and the page POSTs the image straight to `lens.google.com/v3/upload`. No third-party host. This is an unofficial Google endpoint and could change.
- **`--upload litterbox`:** This is what Snipping Lens does. It uploads to litterbox.catbox.moe (public, deleted after 1 hour), then opens `lens.google.com/uploadbyurl?url=...`. Slower, and anyone with the link can see the image for that hour.

## Differences from the original web code
- The 24px frosted blur over the whole screen is left out, so your screen stays readable. The white sheen is folded into the mist.
- The 5-degree hue shift and 2% brightness shift in the gradient animation are left out (barely visible). The slow scale drift is kept.

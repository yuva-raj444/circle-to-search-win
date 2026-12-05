# Circle Lens

Circle to Search for Windows, written in Rust. It sends what you circle straight to Google Lens.

## Use
1. Run `circle-lens.exe`. It sits in the system tray.
2. Press **Alt+Shift+S**, or left-click the tray icon. The screen freezes and dims.
3. Circle or scribble over anything with the **left or right** mouse button.
4. Google Lens opens in your browser with that area. **Esc** cancels.

## Options
```
circle-lens.exe --hotkey ctrl+shift+space     # ctrl/alt/shift/win + A-Z, 0-9, F1-F24, space
circle-lens.exe --upload litterbox            # Snipping Lens method (see below)
```

**Start with Windows:** press Win+R, type `shell:startup`, and put a shortcut to the exe there. Add any options to the shortcut's Target field.

>**Keyboard shortcut conflict:** If you have multiple keyboard languages enabled, Windows may use `Alt+Shift` to switch between them.  
>Go to **Settings → Time & language → Typing → Advanced keyboard settings → Input language hot keys → Between input languages → Change Key Sequence** and choose **Not Assigned**.

## How the image reaches Google
- **Default (direct):** Circle Lens writes a small page to `%TEMP%\circle-lens.html`. Your browser opens it, and the page POSTs the image straight to `lens.google.com/v3/upload`. Nothing waits on an upload first, and no third-party host is involved. This is an unofficial Google endpoint and could change.
- **`--upload litterbox`:** This is what Snipping Lens does. It uploads to litterbox.catbox.moe (public, deleted after 1 hour), then opens `lens.google.com/uploadbyurl?url=…`. It's slower, and anyone with the link can see the image for that hour.

## Build
Install Rust from rustup.rs, then run `cargo build --release`. The exe ends up at `target\release\circle-lens.exe`.
You can also push this folder to GitHub; the included Action builds the exe for you.

# AuraLens

A fast native image viewer for Windows 10 and 11. One `.exe`, written in Rust: Windows
codecs for decoding, Direct2D for drawing. No webview or background service.

## Install

Download from [Releases](https://github.com/MaddyAurora/AuraLens/releases): the `.msi` installs or updates
AuraLens for your account and can make it your default viewer; `AuraLens.exe` runs without installing.

## Use

Open an image with `AuraLens.exe`, drop a file or folder on the window, or press `Ctrl+O`.
To make it the default viewer, choose **Set as default viewer...** from the right-click menu,
then pick AuraLens in the Settings page that opens. If you use the portable exe, first put it where it will stay.
`F1` lists the keyboard shortcuts.

- **Formats:** JPEG, PNG/APNG, GIF, WebP, BMP, TIFF (first page), AVIF, HEIC, ICO, JPEG XR, DDS
  and camera RAW. AVIF, HEIC and RAW use Microsoft's free Store extensions.
- **Order:** follows the Explorer window showing the folder, otherwise by name.
- **Rotation** only changes the view until `Ctrl+S`. JPEGs are rotated without quality loss
  (EXIF flag); PNG, BMP and TIFF are rewritten with their metadata.
- **Crop** always saves a copy next to the original.
- **Delete** goes to the Recycle Bin.
- **Full screen:** double-click the image, `F` or `F11`. Move the mouse to the top or bottom
  edge to bring up the bars.
- **Info (`I`)** shows what is stored in the file: EXIF, GPS, XMP, IPTC, ICC profile, container
  details and text chunks, plus prompt, model, LoRAs, seed and sampler for images made with
  Automatic1111, ComfyUI and AuraCore (also from AuraCore's `.json` beside the image). Click a
  value to copy it. Camera makers' private notes are not decoded.
- **Colours** are converted from the embedded profile to sRGB.

Images above 300 megapixels are shown reduced. Settings are in `%APPDATA%\AuraLens`.

## Build

Install [Rust](https://rustup.rs) (with the Visual Studio C++ build tools it asks for), then
double-click `build.bat`. It creates `dist\AuraLens.exe`. Or by hand:

```powershell
cargo build --release
cargo test
```

The result is `target\release\AuraLens.exe`. `--log <file>` appends startup timings.

`installer\build.ps1` turns that exe into `dist\AuraLens-<version>.msi` (needs the .NET SDK).

To release: raise the version in `Cargo.toml`, write `docs/releases/v<version>.md`, commit, then push a
tag `v<version>`. GitHub builds it, tests installing, updating and removing, and publishes the files.

| File | Contents |
| --- | --- |
| `window.rs` | Win32 window, messages, menus, dialogs, first paint |
| `app.rs` | Viewer state, input, layout, drawing |
| `loader.rs` | Background threads: decode, thumbnails, listing, saving |
| `decode.rs` | Files to pixels, metadata, colour profiles |
| `meta.rs` | Metadata and AI generation settings |
| `gfx.rs` | Direct3D / Direct2D |
| `save.rs` | Rotation and crop output |
| `shell.rs` | Explorer order, Recycle Bin, clipboard, registration |
| `geom.rs` | Orientation and zoom maths |

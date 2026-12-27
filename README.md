# AuraLens

A fast native image viewer for Windows 10 and 11. One `.exe`, written in Rust: Windows
codecs for decoding, Direct2D for drawing. No installer, webview or background service.

## Use

Open an image with `AuraLens.exe`, drop a file or folder on the window, or press `Ctrl+O`.
To make it the default viewer, choose **Set as default viewer...** from the right-click menu,
then pick AuraLens in the Settings page that opens. Put the exe where it will stay first.
`F1` lists the keyboard shortcuts.

- **Formats:** JPEG, PNG/APNG, GIF, WebP, BMP, TIFF (first page), AVIF, HEIC, ICO, JPEG XR, DDS
  and camera RAW. AVIF, HEIC and RAW use Microsoft's free Store extensions.
- **Order:** follows the Explorer window showing the folder, otherwise by name.
- **Rotation** only changes the view until `Ctrl+S`. JPEGs are rotated without quality loss
  (EXIF flag); PNG, BMP and TIFF are rewritten with their metadata.
- **Crop** always saves a copy next to the original.
- **Delete** goes to the Recycle Bin.
- **Colours** are converted from the embedded profile to sRGB.

Images above 300 megapixels are shown reduced. Settings are in `%APPDATA%\AuraLens`.

## Build

```powershell
cargo build --release
cargo test
```

The result is `target\release\AuraLens.exe`. `--log <file>` appends startup timings.

| File | Contents |
| --- | --- |
| `window.rs` | Win32 window, messages, menus, dialogs, first paint |
| `app.rs` | Viewer state, input, layout, drawing |
| `loader.rs` | Background threads: decode, thumbnails, listing, saving |
| `decode.rs` | Files to pixels, metadata, colour profiles |
| `gfx.rs` | Direct3D / Direct2D |
| `save.rs` | Rotation and crop output |
| `shell.rs` | Explorer order, Recycle Bin, clipboard, registration |
| `geom.rs` | Orientation and zoom maths |

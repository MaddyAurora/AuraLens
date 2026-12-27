//! Writing files: lossless JPEG rotation, re-encoding for other formats, crops.
use crate::decode::{self, es, Pixels, Res};
use crate::geom::Orient;
use std::path::{Path, PathBuf};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::StructuredStorage::*;

/// Returns the JPEG with its EXIF orientation set. Image data is untouched.
pub fn jpeg_with_orientation(d: &[u8], o: u16) -> Res<Vec<u8>> {
    let be = |i: usize| d.get(i..i + 2).map(|b| u16::from_be_bytes([b[0], b[1]]) as usize);
    let bad = || "The JPEG structure is damaged".to_string();
    let mut i = 2;
    let mut insert_at = 2;
    while d.get(i) == Some(&0xFF) {
        let m = *d.get(i + 1).ok_or_else(bad)?;
        if m == 0xDA || m == 0xD9 {
            break;
        }
        let end = i + 2 + be(i + 2).ok_or_else(bad)?;
        let seg = d.get(i + 4..end).ok_or_else(bad)?;
        if m == 0xE1 && seg.starts_with(b"Exif\0\0") {
            let t = tiff_with_orientation(&seg[6..], o).ok_or("The EXIF block is damaged")?;
            if t.len() + 8 > 65535 {
                return Err("No room left in the EXIF block".into());
            }
            return Ok([&d[..i], &app1(&t), &d[end..]].concat());
        }
        if m == 0xE0 {
            insert_at = end;
        }
        i = end;
    }
    let mut t = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
    t.extend([o as u8, 0, 0, 0, 0, 0, 0, 0]);
    Ok([&d[..insert_at], &app1(&t), &d[insert_at..]].concat())
}
fn app1(tiff: &[u8]) -> Vec<u8> {
    let n = (tiff.len() + 8) as u16;
    [&[0xFF, 0xE1], &n.to_be_bytes()[..], b"Exif\0\0", tiff].concat()
}
fn tiff_with_orientation(t: &[u8], o: u16) -> Option<Vec<u8>> {
    let le = t.starts_with(b"II");
    let r16 = |i: usize| t.get(i..i + 2).map(|b| [b[0], b[1]]).map(|b| if le { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) });
    let r32 = |i: usize| {
        let b: [u8; 4] = t.get(i..i + 4)?.try_into().ok()?;
        Some(if le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    };
    let w16 = |v: u16| if le { v.to_le_bytes() } else { v.to_be_bytes() };
    let w32 = |v: u32| if le { v.to_le_bytes() } else { v.to_be_bytes() };
    let ifd = r32(4)? as usize;
    let n = r16(ifd)? as usize;
    let mut out = t.to_vec();
    let mut at = n;
    for k in 0..n {
        let e = ifd + 2 + k * 12;
        let tag = r16(e)?;
        if tag == 0x112 {
            out.get_mut(e + 2..e + 12)?.copy_from_slice(&[&w16(3)[..], &w32(1), &w16(o), &[0, 0]].concat());
            return Some(out);
        }
        if tag > 0x112 && at == n {
            at = k;
        }
    }
    // no such tag: move the directory to the end, with one more entry
    let entries = t.get(ifd + 2..ifd + 2 + n * 12)?;
    let next = r32(ifd + 2 + n * 12)?;
    if out.len() % 2 == 1 {
        out.push(0);
    }
    let new = out.len() as u32;
    out[4..8].copy_from_slice(&w32(new));
    out.extend(w16(n as u16 + 1));
    out.extend(&entries[..at * 12]);
    out.extend([&w16(0x112)[..], &w16(3), &w32(1), &w16(o), &[0, 0]].concat());
    out.extend(&entries[at * 12..]);
    out.extend(w32(next));
    Some(out)
}

fn temp_beside(p: &Path) -> PathBuf {
    p.with_file_name(format!(".auralens-{}.tmp", std::process::id()))
}
/// Swaps `tmp` into place in one step, so a failure never leaves a half-written photo.
fn replace(tmp: &Path, dst: &Path) -> Res<()> {
    let r = unsafe {
        ReplaceFileW(&HSTRING::from(dst), &HSTRING::from(tmp), None, REPLACE_FILE_FLAGS(0), None, None).map_err(es)
    };
    if r.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    r
}

pub fn save_rotation(path: &Path, orient: Orient) -> Res<PathBuf> {
    let data = std::fs::read(path).map_err(es)?;
    let tmp = temp_beside(path);
    match decode::sniff(&data) {
        "JPEG" => std::fs::write(&tmp, jpeg_with_orientation(&data, orient.to_exif())?).map_err(es)?,
        f @ ("PNG" | "BMP" | "TIFF") => {
            let o = decode::open(&data)?;
            if decode::is_animated(&data) || unsafe { o.dec.GetFrameCount().unwrap_or(1) } > 1 {
                return Err("Files with several frames or pages can't be rotated in place".into());
            }
            encode(&o, f, &tmp, None, orient).inspect_err(|_| drop(std::fs::remove_file(&tmp)))?;
        }
        f => return Err(format!("Rotation can't be saved to {f} files. Crop saves a rotated copy instead")),
    }
    replace(&tmp, path)?;
    Ok(path.into())
}

/// Saves a crop (raw pixel rect x, y, w, h) next to the original, never over it.
pub fn save_crop(path: &Path, rect: [i32; 4], orient: Orient) -> Res<PathBuf> {
    let data = std::fs::read(path).map_err(es)?;
    let o = decode::open(&data)?;
    let f = match decode::sniff(&data) {
        f @ ("JPEG" | "BMP" | "TIFF") => f,
        _ => "PNG",
    };
    let same = decode::sniff(&data) == f;
    let ext = path.extension().unwrap_or_default().to_string_lossy().to_string();
    let ext = if same { ext } else { "png".into() };
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let dst = (1..)
        .map(|n| path.with_file_name(if n == 1 { format!("{stem}-crop.{ext}") } else { format!("{stem}-crop{n}.{ext}") }))
        .find(|p| !p.exists())
        .unwrap();
    encode(&o, f, &dst, Some(rect), orient).inspect_err(|_| drop(std::fs::remove_file(&dst)))?;
    Ok(dst)
}

fn encode(o: &decode::Opened, format: &str, dst: &Path, crop: Option<[i32; 4]>, orient: Orient) -> Res<()> {
    (|| -> Result<()> {
        unsafe {
            let f = decode::wic();
            let mut src: IWICBitmapSource = o.frame.cast()?;
            let pf = src.GetPixelFormat()?;
            let indexed = [
                GUID_WICPixelFormat1bppIndexed,
                GUID_WICPixelFormat2bppIndexed,
                GUID_WICPixelFormat4bppIndexed,
                GUID_WICPixelFormat8bppIndexed,
            ];
            if indexed.contains(&pf) {
                let c = f.CreateFormatConverter()?;
                c.Initialize(&src, &GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, None, 0., WICBitmapPaletteTypeCustom)?;
                src = c.cast()?;
            }
            if let Some([x, y, w, h]) = crop {
                let c = f.CreateBitmapClipper()?;
                c.Initialize(&src, &WICRect { X: x, Y: y, Width: w, Height: h })?;
                src = c.cast()?;
            }
            if orient != Orient::default() {
                src = f.CreateBitmapFromSource(&src, WICBitmapCacheOnLoad)?.cast()?;
                let flip = if orient.flip { WICBitmapTransformFlipHorizontal } else { WICBitmapTransformRotate0 };
                let rot = [
                    WICBitmapTransformRotate0,
                    WICBitmapTransformRotate90,
                    WICBitmapTransformRotate180,
                    WICBitmapTransformRotate270,
                ][orient.rot as usize];
                for t in [flip, rot] {
                    let r = f.CreateBitmapFlipRotator()?;
                    r.Initialize(&src, t)?;
                    src = r.cast()?;
                }
            }
            let (guid, tag) = match format {
                "JPEG" => (GUID_ContainerFormatJpeg, Some(w!("/app1/ifd/{ushort=274}"))),
                "TIFF" => (GUID_ContainerFormatTiff, Some(w!("/ifd/{ushort=274}"))),
                "BMP" => (GUID_ContainerFormatBmp, None),
                _ => (GUID_ContainerFormatPng, None),
            };
            let s = f.CreateStream()?;
            s.InitializeFromFilename(&HSTRING::from(dst), GENERIC_WRITE.0)?;
            let e = f.CreateEncoder(&guid, std::ptr::null())?;
            e.Initialize(&s, WICBitmapEncoderNoCache)?;
            let (mut fr, mut bag) = (None, None);
            e.CreateNewFrame(&mut fr, &mut bag)?;
            let fr = fr.unwrap();
            if let (Some(b), "JPEG") = (&bag, format) {
                let mut name: Vec<u16> = "ImageQuality\0".encode_utf16().collect();
                let p = PROPBAG2 { pstrName: PWSTR(name.as_mut_ptr()), ..Default::default() };
                b.Write(1, &p, &windows::Win32::System::Variant::VARIANT::from(0.95f32))?;
            }
            fr.Initialize(bag.as_ref())?;
            let (mut w, mut h) = (0, 0);
            src.GetSize(&mut w, &mut h)?;
            fr.SetSize(w, h)?;
            let mut pf = src.GetPixelFormat()?;
            fr.SetPixelFormat(&mut pf)?;
            // keep camera data, AI prompts and the like when the container is the same
            if o.dec.GetContainerFormat()? == guid {
                if let (Ok(r), Ok(w)) = (o.frame.cast::<IWICMetadataBlockReader>(), fr.cast::<IWICMetadataBlockWriter>()) {
                    let _ = w.InitializeFromBlockReader(&r);
                }
                if let (Some(tag), Ok(q)) = (tag, fr.GetMetadataQueryWriter()) {
                    let _ = q.SetMetadataByName(tag, &PROPVARIANT::from(1u16));
                }
            }
            let mut n = 0;
            if o.frame.GetColorContexts(&mut [], &mut n).is_ok() && n > 0 {
                let mut v: Vec<Option<IWICColorContext>> = (0..n).map(|_| f.CreateColorContext().ok()).collect();
                if o.frame.GetColorContexts(&mut v, &mut n).is_ok() {
                    let _ = fr.SetColorContexts(&v);
                }
            }
            fr.WriteSource(&src, std::ptr::null())?;
            fr.Commit()?;
            e.Commit()
        }
    })()
    .map_err(es)
}

/// Applies an orientation on the CPU (for the clipboard).
pub fn upright(p: &Pixels, o: Orient) -> Pixels {
    let (w, h) = o.size(p.w, p.h);
    let mut data = Vec::with_capacity(p.data.len());
    for y in 0..h {
        for x in 0..w {
            let (rx, ry) = o.to_raw(x as f32 + 0.5, y as f32 + 0.5, p.w as f32, p.h as f32);
            let i = (ry as usize * p.w as usize + rx as usize) * 4;
            data.extend_from_slice(&p.data[i..i + 4]);
        }
    }
    Pixels { w, h, data }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("auralens-test-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    /// 40x20 picture: red left half, blue right half.
    fn sample(p: &Path) {
        image::RgbImage::from_fn(40, 20, |x, _| image::Rgb(if x < 20 { [255, 0, 0] } else { [0, 0, 255] })).save(p).unwrap();
    }
    fn at(p: &Pixels, x: u32, y: u32) -> [u8; 3] {
        let i = ((y * p.w + x) * 4) as usize;
        [p.data[i + 2], p.data[i + 1], p.data[i]]
    }
    #[test]
    fn png_rotation_is_written() {
        let d = dir();
        let p = d.join("a.png");
        sample(&p);
        save_rotation(&p, Orient { rot: 1, flip: false }).unwrap();
        let r = decode::full(&p).unwrap();
        assert_eq!((r.w, r.h), (20, 40));
        assert_eq!(at(&r.levels[0], 5, 2), [255, 0, 0]); // left becomes top
        assert_eq!(at(&r.levels[0], 5, 37), [0, 0, 255]);
        std::fs::remove_dir_all(d).unwrap();
    }
    #[test]
    fn crop_matches_flip_then_rotate_order_and_keeps_original() {
        let d = dir();
        let p = d.join("a.png");
        sample(&p);
        let before = std::fs::read(&p).unwrap();
        for (n, o) in (1..=8).map(Orient::from_exif).enumerate() {
            let out = save_crop(&p, [10, 0, 20, 8], o).unwrap();
            assert_eq!(out.file_name().unwrap().to_str().unwrap(), if n == 0 { "a-crop.png".into() } else { format!("a-crop{}.png", n + 1) });
            let got = decode::full(&out).unwrap();
            assert_eq!((got.w, got.h), o.size(20, 8));
            let (rx, _) = o.to_raw(1.5, 1.5, 20., 8.);
            assert_eq!(at(&got.levels[0], 1, 1), if rx < 10. { [255, 0, 0] } else { [0, 0, 255] }, "{o:?}");
        }
        assert_eq!(std::fs::read(&p).unwrap(), before);
        std::fs::remove_dir_all(d).unwrap();
    }
    #[test]
    fn jpeg_orientation_insert_patch_and_grow() {
        let jfif = [&[0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 1, 2][..], &[0xFF, 0xDA, 0, 2, 9, 9]].concat();
        let a = jpeg_with_orientation(&jfif, 6).unwrap();
        assert!(a.starts_with(&jfif[..8]) && a.ends_with(&jfif[8..]));
        let b = jpeg_with_orientation(&a, 3).unwrap();
        assert_eq!(a.len(), b.len());
        assert_eq!(a.iter().zip(&b).filter(|(x, y)| x != y).count(), 1);
        // big-endian EXIF with one other tag (0x132) and no orientation
        let t = b"MM\0*\0\0\0\x08\0\x01\x01\x32\0\x02\0\0\0\x01A\0\0\0\0\0\0\0";
        let g = tiff_with_orientation(t, 8).unwrap();
        let ifd = u32::from_be_bytes(g[4..8].try_into().unwrap()) as usize;
        assert_eq!(&g[ifd..ifd + 14], b"\0\x02\x01\x12\0\x03\0\0\0\x01\0\x08\0\0");
        assert_eq!(&g[ifd + 14..ifd + 16], b"\x01\x32");
        assert!(jpeg_with_orientation(&[0xFF, 0xD8, 0xFF, 0xE1, 0xFF, 0xFF, 0], 1).is_err());
    }
}

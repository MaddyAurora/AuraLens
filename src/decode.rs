//! File -> pixels. Windows Imaging Component does the decoding; the `image` crate
//! handles animation frames, and WebP when the Windows codec is missing.
use crate::geom::Orient;
use image::{AnimationDecoder, ImageDecoder};
use std::io::Cursor;
use std::path::Path;
use windows::core::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::Foundation::{SIZE, WINCODEC_ERR_COMPONENTINITIALIZEFAILURE, WINCODEC_ERR_COMPONENTNOTFOUND};

pub type Res<T> = std::result::Result<T, String>;
pub fn es<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// Premultiplied BGRA, tightly packed.
pub struct Pixels {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

pub struct Decoded {
    /// Raw (unrotated) size of the image itself; levels may be smaller.
    pub w: u32,
    pub h: u32,
    pub orient: Orient,
    pub levels: Vec<Pixels>,
    pub alpha: bool,
    pub hist: Box<[[u32; 256]; 3]>,
    pub format: &'static str,
    pub animated: bool,
}

/// Above this many pixels an image is reduced while decoding, to keep memory sane.
const MAX_PIXELS: u64 = 300_000_000;

thread_local! {
    static WIC: IWICImagingFactory = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).expect("WIC")
    };
}
pub fn wic() -> IWICImagingFactory {
    WIC.with(|f| f.clone())
}

pub fn sniff(b: &[u8]) -> &'static str {
    let brand = b.get(4..12).unwrap_or(&[]);
    match b {
        [0xFF, 0xD8, ..] => "JPEG",
        [0x89, b'P', b'N', b'G', ..] => "PNG",
        [b'G', b'I', b'F', ..] => "GIF",
        [b'B', b'M', ..] => "BMP",
        [b'R', b'I', b'F', b'F', ..] if b.get(8..12) == Some(b"WEBP") => "WebP",
        [b'I', b'I', 42, 0, ..] | [b'M', b'M', 0, 42, ..] => "TIFF",
        _ if brand.starts_with(b"ftypavi") => "AVIF",
        _ if brand.starts_with(b"ftyp") => "HEIF",
        _ => "",
    }
}

pub fn is_animated(b: &[u8]) -> bool {
    match sniff(b) {
        "GIF" => true,
        "WebP" => b.get(12..16) == Some(b"VP8X") && b.get(20).is_some_and(|f| f & 2 != 0),
        "PNG" => {
            let mut i = 8;
            while let Some(h) = b.get(i..i + 8) {
                match &h[4..8] {
                    b"acTL" => return true,
                    b"IDAT" => return false,
                    _ => i += 12 + u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as usize,
                }
            }
            false
        }
        _ => false,
    }
}

/// An open WIC decoder together with the bytes it reads from.
pub struct Opened<'a> {
    pub dec: IWICBitmapDecoder,
    pub frame: IWICBitmapFrameDecode,
    _data: std::marker::PhantomData<&'a [u8]>,
}
pub fn open(data: &[u8]) -> Res<Opened<'_>> {
    unsafe {
        let f = wic();
        let s = f.CreateStream().map_err(es)?;
        s.InitializeFromMemory(data).map_err(es)?;
        let dec = f
            .CreateDecoderFromStream(&s, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .map_err(|e| match e.code() {
                WINCODEC_ERR_COMPONENTNOTFOUND | WINCODEC_ERR_COMPONENTINITIALIZEFAILURE => {
                    "Windows has no codec for this file".into()
                }
                _ => es(e),
            })?;
        let frame = dec.GetFrame(0).map_err(es)?;
        Ok(Opened { dec, frame, _data: std::marker::PhantomData })
    }
}

fn meta(q: &IWICMetadataQueryReader, name: &str) -> Option<String> {
    unsafe {
        let mut v = PROPVARIANT::default();
        q.GetMetadataByName(&HSTRING::from(name), &mut v).ok()?;
        let p = PropVariantToStringAlloc(&v).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.map(|s| s.trim().trim_matches('\0').to_string()).filter(|s| !s.is_empty())
    }
}

/// EXIF orientation. HEIF/AVIF codecs already return upright pixels.
pub fn orientation(o: &Opened, format: &str) -> Orient {
    if matches!(format, "HEIF" | "AVIF") {
        return Orient::default();
    }
    let v = unsafe { o.frame.GetMetadataQueryReader().ok() }
        .and_then(|q| meta(&q, "System.Photo.Orientation"))
        .and_then(|s| s.parse().ok());
    Orient::from_exif(v.unwrap_or(1))
}

/// Upright size, from the header only.
pub fn dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let o = open(data).ok()?;
    let (mut w, mut h) = (0, 0);
    unsafe { o.frame.GetSize(&mut w, &mut h).ok()? };
    Some(orientation(&o, sniff(data)).size(w, h))
}

/// The main camera settings, through Windows' codecs.
pub fn photo_info(data: &[u8]) -> Vec<(&'static str, String)> {
    let mut out = vec![];
    let Ok(o) = open(data) else { return out };
    let Ok(q) = (unsafe { o.frame.GetMetadataQueryReader() }) else { return out };
    let num = |n: &str| meta(&q, n).and_then(|s| s.replace(',', ".").parse::<f64>().ok()).filter(|v| *v > 0.);
    if let Some(d) = ["/app1/ifd/exif/{ushort=36867}", "/ifd/exif/{ushort=36867}", "/ifd/{ushort=34665}/{ushort=36867}"]
        .iter()
        .find_map(|n| meta(&q, n))
    {
        out.push(("Taken", d.replacen(':', "-", 2)));
    }
    let maker = meta(&q, "System.Photo.CameraManufacturer").unwrap_or_default();
    if let Some(m) = meta(&q, "System.Photo.CameraModel") {
        out.push(("Camera", if m.starts_with(&maker) { m } else { format!("{maker} {m}") }));
    }
    if let Some(m) = meta(&q, "System.Photo.LensModel") {
        out.push(("Lens", m));
    }
    let mut e = vec![];
    if let Some(v) = num("System.Photo.ExposureTime") {
        e.push(if v < 0.5 { format!("1/{:.0} s", 1. / v) } else { format!("{v:.1} s") });
    }
    if let Some(v) = num("System.Photo.FNumber") {
        e.push(format!("f/{v:.1}"));
    }
    if let Some(v) = num("System.Photo.ISOSpeed") {
        e.push(format!("ISO {v}"));
    }
    if !e.is_empty() {
        out.push(("Exposure", e.join("  ")));
    }
    if let Some(v) = num("System.Photo.FocalLength") {
        out.push(("Focal", format!("{v:.0} mm")));
    }
    if let Some(s) = meta(&q, "System.ApplicationName") {
        out.push(("Software", s));
    }
    out
}

/// The embedded profile, when it is something other than sRGB.
fn foreign_profile(frame: &IWICBitmapFrameDecode) -> Option<IWICColorContext> {
    unsafe {
        let f = wic();
        let mut n = 0;
        frame.GetColorContexts(&mut [], &mut n).ok()?;
        if n == 0 {
            return None;
        }
        let mut v: Vec<Option<IWICColorContext>> = (0..n).map(|_| f.CreateColorContext().ok()).collect();
        frame.GetColorContexts(&mut v, &mut n).ok()?;
        for c in v.into_iter().flatten() {
            if c.GetType().ok()? == WICColorContextProfile {
                let mut len = 0;
                let _ = c.GetProfileBytes(&mut [], &mut len);
                let mut b = vec![0u8; len as usize];
                c.GetProfileBytes(&mut b, &mut len).ok()?;
                let name = profile_name(&b).unwrap_or_else(|| "Embedded".into());
                return (!name.contains("sRGB")).then_some(c);
            }
            if c.GetExifColorSpace().ok()? == 2 {
                return Some(c);
            }
        }
        None
    }
}

fn profile_name(b: &[u8]) -> Option<String> {
    profile_text(b, b"desc")
}
/// A text tag of an ICC profile, in any of the three forms profiles use.
pub fn profile_text(b: &[u8], tag: &[u8; 4]) -> Option<String> {
    let u = |i: usize| Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?) as usize);
    for i in 0..u(128)?.min(100) {
        let e = 132 + i * 12;
        if b.get(e..e + 4)? == tag {
            let o = u(e + 4)?;
            return match b.get(o..o + 4)? {
                b"desc" => {
                    let n = u(o + 8)?.saturating_sub(1);
                    Some(String::from_utf8_lossy(b.get(o + 12..o + 12 + n)?).into())
                }
                b"text" => {
                    let n = u(e + 8)?.checked_sub(8)?;
                    Some(String::from_utf8_lossy(b.get(o + 8..o + 8 + n)?).into())
                }
                _ => {
                    let (n, at) = (u(o + 20)?, u(o + 24)?);
                    let s: Vec<u16> =
                        b.get(o + at..o + at + n)?.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                    Some(String::from_utf16_lossy(&s))
                }
            };
        }
    }
    None
}

/// Reads a source as sRGB premultiplied BGRA.
fn read(src: &IWICBitmapSource, profile: Option<&IWICColorContext>) -> Res<Pixels> {
    unsafe {
        let f = wic();
        let mut src = src.clone();
        if let Some(p) = profile {
            let go = || -> Result<IWICBitmapSource> {
                let dst = f.CreateColorContext()?;
                dst.InitializeFromExifColorSpace(1)?;
                let t = f.CreateColorTransformer()?;
                t.Initialize(&src, p, &dst, &GUID_WICPixelFormat32bppBGRA)?;
                t.cast()
            };
            if let Ok(t) = go() {
                src = t;
            }
        }
        let c = f.CreateFormatConverter().map_err(es)?;
        c.Initialize(&src, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0., WICBitmapPaletteTypeCustom)
            .map_err(es)?;
        let (mut w, mut h) = (0, 0);
        c.GetSize(&mut w, &mut h).map_err(es)?;
        let stride = w as usize * 4;
        let mut data = vec![0u8; stride * h as usize];
        c.CopyPixels(std::ptr::null(), stride as u32, &mut data).map_err(es)?;
        Ok(Pixels { w, h, data })
    }
}

fn scaled(frame: &IWICBitmapFrameDecode, w: u32, h: u32) -> Res<IWICBitmapSource> {
    unsafe {
        let s = wic().CreateBitmapScaler().map_err(es)?;
        s.Initialize(frame, w.max(1), h.max(1), WICBitmapInterpolationModeFant).map_err(es)?;
        s.cast().map_err(es)
    }
}

/// Halves an image with a 2x2 box filter, split across threads.
fn halve(p: &Pixels) -> Pixels {
    let (w, h) = ((p.w / 2).max(1), (p.h / 2).max(1));
    let (sw, dw) = (p.w as usize * 4, w as usize * 4);
    let mut data = vec![0u8; dw * h as usize];
    let threads = if p.data.len() > 8_000_000 { 6 } else { 1 };
    let rows = (h as usize).div_ceil(threads);
    std::thread::scope(|s| {
        for (n, out) in data.chunks_mut(rows * dw).enumerate() {
            let p = &p;
            s.spawn(move || {
                for (i, row) in out.chunks_exact_mut(dw).enumerate() {
                    let y = (n * rows + i) * 2;
                    let a = &p.data[y * sw..][..sw];
                    let b = if y + 1 < p.h as usize { &p.data[(y + 1) * sw..][..sw] } else { a };
                    if sw < 8 {
                        row.copy_from_slice(&a[..4]);
                        continue;
                    }
                    for ((d, a), b) in row.chunks_exact_mut(4).zip(a.chunks_exact(8)).zip(b.chunks_exact(8)) {
                        for c in 0..4 {
                            d[c] = ((a[c] as u16 + a[c + 4] as u16 + b[c] as u16 + b[c + 4] as u16 + 2) >> 2) as u8;
                        }
                    }
                }
            });
        }
    });
    Pixels { w, h, data }
}

fn finish(p: Pixels, w: u32, h: u32, orient: Orient, format: &'static str) -> Decoded {
    let mut levels = vec![p];
    while levels.last().map(|l| l.w.max(l.h) > 1024).unwrap() {
        let n = halve(levels.last().unwrap());
        levels.push(n);
    }
    let mut hist = Box::new([[0u32; 256]; 3]);
    let mut alpha = false;
    for px in levels.last().unwrap().data.chunks_exact(4) {
        alpha |= px[3] != 255;
        for c in 0..3 {
            hist[c][px[2 - c] as usize] += 1;
        }
    }
    Decoded { w, h, orient, levels, alpha, hist, format, animated: false }
}

pub fn full(path: &Path) -> Res<Decoded> {
    let data = std::fs::read(path).map_err(es)?;
    if data.is_empty() {
        return Err("The file is empty".into());
    }
    let format = sniff(&data);
    let animated = is_animated(&data);
    if animated {
        if let Some(Ok((p, _))) = frames(&data).and_then(|mut f| f.next().ok_or("no frames".to_string())).ok() {
            let (w, h) = (p.w, p.h);
            let mut d = finish(p, w, h, Orient::default(), format);
            d.animated = true;
            return Ok(d);
        }
    }
    let o = match open(&data) {
        Ok(o) => o,
        Err(_) if format == "WebP" => {
            let p = webp_still(&data)?;
            let (w, h) = (p.w, p.h);
            return Ok(finish(p, w, h, Orient::default(), format));
        }
        Err(e) => return Err(e),
    };
    let (mut w, mut h) = (0, 0);
    unsafe { o.frame.GetSize(&mut w, &mut h).map_err(es)? };
    let prof = foreign_profile(&o.frame);
    let n = w as u64 * h as u64;
    let src: IWICBitmapSource = if n > MAX_PIXELS {
        let k = (MAX_PIXELS as f64 / n as f64).sqrt();
        scaled(&o.frame, (w as f64 * k) as u32, (h as f64 * k) as u32)?
    } else {
        o.frame.cast().map_err(es)?
    };
    let p = read(&src, prof.as_ref())?;
    Ok(finish(p, w, h, orientation(&o, format), format))
}

/// Something quick to show while `full` runs. None when it would not help.
pub fn preview(path: &Path) -> Option<Decoded> {
    let data = std::fs::read(path).ok()?;
    let format = sniff(&data);
    if is_animated(&data) {
        return None;
    }
    let o = open(&data).ok()?;
    let (mut w, mut h) = (0, 0);
    unsafe { o.frame.GetSize(&mut w, &mut h).ok()? };
    if (w as u64 * h as u64) < 3_000_000 {
        return None;
    }
    let orient = orientation(&o, format);
    if format == "JPEG" {
        // JPEG can be decoded directly at 1/2, 1/4 or 1/8 size
        let k = if w.max(h) > 5000 { 8 } else { 4 };
        let src = scaled(&o.frame, w.div_ceil(k), h.div_ceil(k)).ok()?;
        let p = read(&src, foreign_profile(&o.frame).as_ref()).ok()?;
        return Some(finish(p, w, h, orient, format));
    }
    let p = shell_thumb(path, 1024, true)?;
    let (w, h) = orient.size(w, h);
    Some(finish(p, w, h, Orient::default(), format))
}

/// Thumbnail from the Windows thumbnail cache (upright).
pub fn shell_thumb(path: &Path, size: i32, cached_only: bool) -> Option<Pixels> {
    unsafe {
        let _ = wic(); // makes sure COM is up on this thread
        let f: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(path), None).ok()?;
        let mut fl = SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK;
        if cached_only {
            fl |= SIIGBF_INCACHEONLY;
        }
        let bmp = f.GetImage(SIZE { cx: size, cy: size }, fl).ok()?;
        let mut b = BITMAP::default();
        GetObjectW(bmp.into(), size_of::<BITMAP>() as i32, Some(&mut b as *mut _ as _));
        let (w, h) = (b.bmWidth, b.bmHeight.abs());
        let mut data = vec![0u8; (w * h * 4) as usize];
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = CreateCompatibleDC(None);
        let n = GetDIBits(dc, bmp, 0, h as u32, Some(data.as_mut_ptr() as _), &mut bi, DIB_RGB_COLORS);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(bmp.into());
        if n == 0 || w == 0 {
            return None;
        }
        if data.chunks_exact(4).all(|p| p[3] == 0) {
            data.chunks_exact_mut(4).for_each(|p| p[3] = 255);
        }
        Some(Pixels { w: w as u32, h: h as u32, data })
    }
}

fn premultiply(w: u32, h: u32, mut data: Vec<u8>) -> Pixels {
    for p in data.chunks_exact_mut(4) {
        let a = p[3] as u16;
        let m = |v: u8| ((v as u16 * a + 127) / 255) as u8;
        let (r, g, b) = (m(p[0]), m(p[1]), m(p[2]));
        (p[0], p[1], p[2]) = (b, g, r);
    }
    Pixels { w, h, data }
}

fn webp_still(data: &[u8]) -> Res<Pixels> {
    let d = image::codecs::webp::WebPDecoder::new(Cursor::new(data)).map_err(es)?;
    let _ = d.dimensions();
    let i = image::DynamicImage::from_decoder(d).map_err(es)?.into_rgba8();
    Ok(premultiply(i.width(), i.height(), i.into_raw()))
}

type FrameIter<'a> = Box<dyn Iterator<Item = Res<(Pixels, u32)>> + 'a>;
/// Fully composed animation frames with their delay in milliseconds.
pub fn frames(data: &[u8]) -> Res<FrameIter<'_>> {
    let c = Cursor::new(data);
    let f = match sniff(data) {
        "GIF" => image::codecs::gif::GifDecoder::new(c).map_err(es)?.into_frames(),
        "WebP" => image::codecs::webp::WebPDecoder::new(c).map_err(es)?.into_frames(),
        _ => image::codecs::png::PngDecoder::new(c).map_err(es)?.apng().map_err(es)?.into_frames(),
    };
    Ok(Box::new(f.map(|f| {
        let f = f.map_err(es)?;
        let (n, d) = f.delay().numer_denom_ms();
        let ms = n / d.max(1);
        let b = f.into_buffer();
        // browsers treat tiny delays as 100 ms; files rely on that
        Ok((premultiply(b.width(), b.height(), b.into_raw()), if ms <= 10 { 100 } else { ms }))
    })))
}

//! Everything a file says about itself: container details, EXIF, XMP, IPTC, ICC, text
//! chunks, and generation settings from Automatic1111, ComfyUI and AuraCore.
use crate::decode::sniff;
use exif::{In, Tag, Value as Ev};
use serde_json::{Map, Value};
use std::io::Cursor;
use std::path::Path;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Section {
    pub title: String,
    pub rows: Vec<(String, String)>,
    /// Starts closed: long technical lists.
    pub closed: bool,
}
impl Section {
    fn new(title: impl Into<String>) -> Self {
        Self { title: title.into(), ..Default::default() }
    }
    fn closed(title: impl Into<String>) -> Self {
        Self { closed: true, ..Self::new(title) }
    }
    fn add(&mut self, k: impl Into<String>, v: impl Into<String>) {
        let v = v.into().replace("\r\n", "\n");
        let v = v.trim_matches(|c: char| c == '\0' || c.is_whitespace());
        if !v.is_empty() {
            self.rows.push((k.into(), v.into()));
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Meta {
    pub ai: Vec<Section>,
    pub file: Section,
    pub rest: Vec<Section>,
}
impl Meta {
    pub fn text(&self) -> String {
        let mut o = String::new();
        for s in self.ai.iter().chain([&self.file]).chain(&self.rest) {
            o += &format!("[{}]\r\n", s.title);
            for (k, v) in &s.rows {
                o += &format!("{k}: {}\r\n", v.replace('\n', "\r\n"));
            }
            o += "\r\n";
        }
        o
    }
}

/// Raw blocks pulled out of the container.
#[derive(Default)]
struct Blocks {
    exif: Option<Vec<u8>>,
    xmp: Vec<Vec<u8>>,
    icc: Vec<u8>,
    iptc: Vec<u8>,
    text: Vec<(String, String)>,
    c2pa: bool,
}

fn be16(b: &[u8], i: usize) -> Option<usize> {
    Some(u16::from_be_bytes(b.get(i..i + 2)?.try_into().ok()?) as usize)
}
fn be32(b: &[u8], i: usize) -> Option<usize> {
    Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?) as usize)
}
fn le32(b: &[u8], i: usize) -> Option<usize> {
    Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?) as usize)
}
fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| c as char).collect()
}
/// UTF-8 where it is valid, Latin-1 otherwise.
fn text(b: &[u8]) -> String {
    std::str::from_utf8(b).map(str::to_string).unwrap_or_else(|_| latin1(b))
}
/// Compressed text is limited to 64 MB, so a tiny malicious file can't fill the memory.
fn inflate(b: &[u8]) -> Option<Vec<u8>> {
    miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(b, 64 << 20).ok()
}

pub fn read(path: &Path, data: &[u8]) -> Meta {
    let format = sniff(data);
    let mut m = Meta { file: Section::new("File"), ..Default::default() };
    file_rows(path, data.len(), &mut m.file);
    if let Some((w, h)) = crate::decode::dimensions(data) {
        m.file.add("Pixels", format!("{w} x {h}  ({:.1} MP)", w as f64 * h as f64 / 1e6));
    }
    m.file.add("Format", format);
    let mut b = Blocks::default();
    match format {
        "PNG" => png(data, &mut b, &mut m.rest),
        "JPEG" => jpeg(data, &mut b, &mut m.rest),
        "WebP" => webp(data, &mut b, &mut m.rest),
        "GIF" => gif(data, &mut b, &mut m.rest),
        _ => {}
    }
    if b.xmp.is_empty() && !matches!(format, "PNG" | "JPEG" | "WebP" | "BMP") {
        // HEIF, AVIF, TIFF, GIF and RAW store the packet as plain text
        if let Some(s) = memchr::memmem::find(data, b"<x:xmpmeta") {
            if let Some(e) = memchr::memmem::find(&data[s..], b"</x:xmpmeta>") {
                b.xmp.push(data[s..s + e + 12].to_vec());
            }
        }
    }
    let exif = read_exif(format, data, &mut b, &mut m.rest);
    if !exif && !matches!(format, "PNG" | "GIF" | "BMP" | "WebP") {
        // containers only Windows understands, such as some camera RAW files
        let mut s = Section::new("Camera");
        for (k, v) in crate::decode::photo_info(data) {
            s.add(k, v);
        }
        push(&mut m.rest, s);
    }
    for x in &b.xmp {
        xmp(&String::from_utf8_lossy(x), &mut m.rest, &mut b.text);
    }
    iptc(&b.iptc, &mut m.rest);
    icc(&b.icc, &mut m.rest);
    if b.c2pa {
        m.file.add("Credentials", "C2PA Content Credentials are embedded (not verified)");
    }
    m.ai = generation(&b.text, path);
    let mut t = Section::closed("Embedded text");
    for (k, v) in b.text {
        t.add(k, v);
    }
    push(&mut m.rest, t);
    m
}
fn push(v: &mut Vec<Section>, s: Section) {
    if !s.rows.is_empty() {
        v.push(s);
    }
}

fn file_rows(path: &Path, len: usize, s: &mut Section) {
    let ms = |t: std::io::Result<std::time::SystemTime>| {
        let d = t.ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(crate::app::date_text(d.as_millis() as u64))
    };
    s.add("Name", path.file_name().unwrap_or_default().to_string_lossy());
    s.add("Folder", path.parent().unwrap_or(path).to_string_lossy());
    s.add("Size", crate::app::size_text(len as u64));
    if let Ok(m) = std::fs::metadata(path) {
        s.add("Created", ms(m.created()).unwrap_or_default());
        s.add("Modified", ms(m.modified()).unwrap_or_default());
    }
}

// ---- containers ------------------------------------------------------------

fn png(d: &[u8], b: &mut Blocks, out: &mut Vec<Section>) {
    let mut s = Section::new("PNG");
    let mut i = 8;
    while let (Some(n), Some(kind)) = (be32(d, i), d.get(i + 4..i + 8)) {
        let Some(c) = i.checked_add(8).and_then(|a| d.get(a..a.checked_add(n)?)) else { break };
        match kind {
            b"IHDR" if n >= 13 => {
                s.add("Bit depth", c[8].to_string());
                let t = ["Greyscale", "?", "RGB", "Palette", "Greyscale + alpha", "?", "RGB + alpha"];
                s.add("Colour type", *t.get(c[9] as usize).unwrap_or(&"?"));
                s.add("Interlace", if c[12] == 1 { "Adam7" } else { "" });
            }
            b"gAMA" => s.add("Gamma", be32(c, 0).filter(|g| *g > 0).map(|g| format!("{:.2}", 1e5 / g as f64)).unwrap_or_default()),
            b"sRGB" => {
                let t = ["Perceptual", "Relative colorimetric", "Saturation", "Absolute colorimetric"];
                s.add("sRGB intent", *c.first().and_then(|i| t.get(*i as usize)).unwrap_or(&"?"));
            }
            b"pHYs" => {
                if let (Some(x), Some(y), Some(1)) = (be32(c, 0), be32(c, 4), c.get(8)) {
                    s.add("Resolution", format!("{:.0} x {:.0} dpi", x as f64 * 0.0254, y as f64 * 0.0254));
                }
            }
            b"tIME" if n == 7 => {
                let y = be16(c, 0).unwrap_or(0);
                s.add("Modified", format!("{y:04}-{:02}-{:02} {:02}:{:02}:{:02}", c[2], c[3], c[4], c[5], c[6]));
            }
            b"acTL" => s.add("Frames", be32(c, 0).unwrap_or(0).to_string()),
            b"iCCP" => {
                if let Some(z) = c.iter().position(|x| *x == 0) {
                    b.icc = c.get(z + 2..).and_then(inflate).unwrap_or_default();
                }
            }
            b"eXIf" => b.exif = Some(c.to_vec()),
            b"caBX" => b.c2pa = true,
            b"tEXt" | b"zTXt" | b"iTXt" => {
                if let Some((k, v)) = png_text(kind, c) {
                    if k == "XML:com.adobe.xmp" { b.xmp.push(v.into_bytes()) } else { b.text.push((k, v)) }
                }
            }
            b"IEND" => break,
            _ => {}
        }
        i += 12 + n;
    }
    push(out, s);
}
fn png_text(kind: &[u8], c: &[u8]) -> Option<(String, String)> {
    let z = c.iter().position(|x| *x == 0)?;
    let (k, r) = (latin1(&c[..z]), &c[z + 1..]);
    let v = match kind {
        b"tEXt" => text(r),
        b"zTXt" => text(&inflate(r.get(1..)?)?),
        _ => {
            let mut p = r.get(2..)?.splitn(3, |x| *x == 0);
            let body = p.nth(2)?;
            if r[0] == 1 { text(&inflate(body)?) } else { text(body) }
        }
    };
    Some((k, v))
}

fn jpeg(d: &[u8], b: &mut Blocks, out: &mut Vec<Section>) {
    let mut s = Section::new("JPEG");
    let mut icc: Vec<(u8, &[u8])> = vec![];
    let mut ext: Vec<(usize, &[u8])> = vec![];
    let mut i = 2;
    while d.get(i) == Some(&0xFF) {
        let Some(&m) = d.get(i + 1) else { break };
        if m == 0xFF {
            i += 1; // padding
            continue;
        }
        if m == 0xDA || m == 0xD9 {
            break;
        }
        let Some(c) = be16(d, i + 2).and_then(|n| d.get(i + 4..(i + 2).checked_add(n)?)) else { break };
        match m {
            0xE0 if c.starts_with(b"JFIF\0") && c.len() >= 12 => {
                s.add("JFIF version", format!("{}.{:02}", c[5], c[6]));
                let u = ["", " dpi", " dpcm"].get(c[7] as usize).unwrap_or(&"");
                s.add("Resolution", format!("{} x {}{u}", be16(c, 8).unwrap(), be16(c, 10).unwrap()));
            }
            0xE1 if c.starts_with(b"Exif\0") && b.exif.is_none() => b.exif = c.get(6..).map(Into::into),
            0xE1 if c.starts_with(b"http://ns.adobe.com/xap/1.0/\0") => b.xmp.push(c[29..].to_vec()),
            0xE1 if c.starts_with(b"http://ns.adobe.com/xmp/extension/\0") => {
                if let (Some(o), Some(p)) = (be32(c, 71), c.get(75..)) {
                    ext.push((o, p));
                }
            }
            0xE2 if c.starts_with(b"ICC_PROFILE\0") && c.len() > 14 => icc.push((c[12], &c[14..])),
            0xE2 if c.starts_with(b"MPF\0") => s.add("Multi-picture", "Yes"),
            0xEB => b.c2pa |= memchr::memmem::find(c, b"c2pa").is_some(),
            0xED if c.starts_with(b"Photoshop 3.0\0") => photoshop(&c[14..], b),
            0xFE => b.text.push(("Comment".into(), text(c))),
            0xC0..=0xCF if !matches!(m, 0xC4 | 0xC8 | 0xCC) && c.len() > 5 => {
                let t = match m {
                    0xC0 => "Baseline",
                    0xC1 => "Extended sequential",
                    0xC2 => "Progressive",
                    0xC3 => "Lossless",
                    _ => "Other",
                };
                s.add("Encoding", t);
                s.add("Bits per sample", c[0].to_string());
                s.add("Components", c[5].to_string());
                if let (3, Some(y), Some(q)) = (c[5], c.get(7), c.get(10)) {
                    let (h, v) = ((y >> 4) / (q >> 4).max(1), (y & 15) / (q & 15).max(1));
                    let t = match (h, v) {
                        (1, 1) => "4:4:4",
                        (2, 1) => "4:2:2",
                        (2, 2) => "4:2:0",
                        (1, 2) => "4:4:0",
                        (4, 1) => "4:1:1",
                        _ => "Other",
                    };
                    s.add("Chroma", t);
                }
            }
            _ => {}
        }
        i += 4 + c.len();
    }
    icc.sort_by_key(|x| x.0);
    b.icc = icc.into_iter().flat_map(|x| x.1.iter().copied()).collect();
    ext.sort_by_key(|x| x.0);
    if !ext.is_empty() {
        b.xmp.push(ext.into_iter().flat_map(|x| x.1.iter().copied()).collect());
    }
    push(out, s);
}
fn photoshop(d: &[u8], b: &mut Blocks) {
    let mut i = 0;
    while d.get(i..i + 4) == Some(b"8BIM") {
        let Some(id) = be16(d, i + 4) else { return };
        let Some(&n) = d.get(i + 6) else { return };
        let at = i + 6 + (n as usize + 2) / 2 * 2;
        let Some(len) = be32(d, at) else { return };
        let Some(c) = d.get(at + 4..).and_then(|x| x.get(..len)) else { return };
        if id == 0x0404 {
            b.iptc = c.to_vec();
        }
        i = at + 4 + len + len % 2;
    }
}

fn webp(d: &[u8], b: &mut Blocks, out: &mut Vec<Section>) {
    let mut s = Section::new("WebP");
    let (mut i, mut frames) = (12, 0);
    while let (Some(k), Some(n)) = (d.get(i..i + 4), le32(d, i + 4)) {
        let Some(c) = d.get(i + 8..).and_then(|x| x.get(..n)) else { break };
        match k {
            b"VP8 " => s.add("Encoding", "Lossy"),
            b"VP8L" => s.add("Encoding", "Lossless"),
            b"VP8X" => s.add("Alpha", if c.first().is_some_and(|f| f & 16 != 0) { "Yes" } else { "No" }),
            b"ANMF" => frames += 1,
            b"EXIF" => b.exif = Some(c.strip_prefix(b"Exif\0\0").unwrap_or(c).to_vec()),
            b"XMP " => b.xmp.push(c.to_vec()),
            b"ICCP" => b.icc = c.to_vec(),
            b"C2PA" => b.c2pa = true,
            _ => {}
        }
        i += 8 + n + n % 2;
    }
    if frames > 0 {
        s.add("Frames", frames.to_string());
    }
    push(out, s);
}

fn gif(d: &[u8], b: &mut Blocks, out: &mut Vec<Section>) {
    let mut s = Section::new("GIF");
    s.add("Version", latin1(d.get(3..6).unwrap_or_default()));
    let table = |f: u8| if f & 128 != 0 { 3 << ((f & 7) + 1) } else { 0 };
    let mut frames = 0;
    let mut go = || -> Option<()> {
        let mut i = 13 + table(*d.get(10)?);
        let blocks = |i: &mut usize| -> Option<Vec<u8>> {
            let mut v = vec![];
            loop {
                let n = *d.get(*i)? as usize;
                *i += 1;
                if n == 0 {
                    return Some(v);
                }
                v.extend(d.get(*i..*i + n)?);
                *i += n;
            }
        };
        loop {
            match d.get(i)? {
                0x2C => {
                    frames += 1;
                    i += 11 + table(*d.get(i + 9)?);
                    while *d.get(i)? != 0 {
                        i += 1 + d[i] as usize;
                    }
                    i += 1;
                }
                0x21 => {
                    let k = *d.get(i + 1)?;
                    i += 2;
                    let v = blocks(&mut i)?;
                    if k == 0xFE {
                        b.text.push(("Comment".into(), text(&v)));
                    } else if k == 0xFF && v.starts_with(b"NETSCAPE2.0") && v.len() >= 14 {
                        let n = u16::from_le_bytes([v[12], v[13]]);
                        s.add("Loops", if n == 0 { "Forever".into() } else { n.to_string() });
                    }
                }
                _ => return None,
            }
        }
    };
    go();
    s.add("Frames", frames.to_string());
    push(out, s);
}

// ---- EXIF ------------------------------------------------------------------

fn spaced(name: &str) -> String {
    let c: Vec<char> = name.chars().collect();
    let mut o = String::new();
    for (i, ch) in c.iter().enumerate() {
        let up = ch.is_uppercase();
        if i > 0 && up && (c[i - 1].is_lowercase() || c.get(i + 1).is_some_and(|n| n.is_lowercase()) && c[i - 1].is_uppercase()) {
            o.push(' ');
        }
        o.push(*ch);
    }
    o
}
fn user_comment(b: &[u8]) -> String {
    if let Some(r) = b.strip_prefix(b"UNICODE\0") {
        // the byte order is not stated anywhere: Latin text shows which half is zero
        let zeros = |k: usize| r.iter().skip(k).step_by(2).take(64).filter(|x| **x == 0).count();
        let be = zeros(0) > zeros(1);
        let u: Vec<u16> =
            r.chunks_exact(2).map(|c| if be { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) }).collect();
        return String::from_utf16_lossy(&u);
    }
    let r = b.strip_prefix(b"ASCII\0\0\0").or(b.strip_prefix(&[0; 8])).unwrap_or(b);
    text(r)
}

fn read_exif(format: &str, data: &[u8], b: &mut Blocks, out: &mut Vec<Section>) -> bool {
    let mut r = exif::Reader::new();
    r.continue_on_error(true);
    let e = match b.exif.take() {
        Some(raw) => r.read_raw(raw),
        None if matches!(format, "PNG" | "JPEG" | "WebP" | "GIF" | "BMP") => return false,
        None => r.read_from_container(&mut Cursor::new(data)),
    };
    let e = match e.or_else(|e| e.distill_partial_result(|_| {})) {
        Ok(e) => e,
        Err(_) => return false,
    };
    let (mut img, mut cam, mut gps, mut thumb) =
        (Section::new("Image (EXIF)"), Section::new("Camera (EXIF)"), Section::new("Location (GPS)"), Section::closed("Thumbnail (EXIF)"));
    for f in e.fields() {
        let ascii = |v: &Vec<Vec<u8>>| v.iter().map(|x| text(x)).collect::<Vec<_>>().join(", ");
        // Windows' own "XP" tags hold UTF-16 text in byte fields
        let xp = [(0x9c9b, "XP Title"), (0x9c9c, "XP Comment"), (0x9c9d, "XP Author"), (0x9c9e, "XP Keywords"), (0x9c9f, "XP Subject")];
        let named = xp.iter().find(|x| x.0 == f.tag.number()).map(|x| x.1);
        let name = match (named, f.tag.to_string()) {
            (Some(n), _) => n.to_string(),
            (_, n) if n.starts_with("Tag(") => format!("Tag 0x{:04X}", f.tag.number()),
            (_, n) if n == "PhotographicSensitivity" => "ISO".into(),
            (_, n) => spaced(&n),
        };
        let val = match &f.value {
            Ev::Byte(v) if named.is_some() => {
                String::from_utf16_lossy(&v.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>())
            }
            Ev::Ascii(v) => ascii(v),
            // some writers store the comment as plain bytes
            Ev::Undefined(v, _) | Ev::Byte(v) if f.tag == Tag::UserComment => user_comment(v),
            Ev::Rational(v) if f.tag == Tag::ExposureTime && v.first().is_some_and(|t| t.to_f64() > 0. && t.to_f64() < 0.5) => {
                format!("1/{:.0} s", 1. / v[0].to_f64())
            }
            Ev::Undefined(v, _) if f.tag == Tag::MakerNote => format!("{} bytes (maker's private data)", v.len()),
            Ev::Undefined(v, _) if v.len() > 64 => format!("{} bytes", v.len()),
            Ev::Byte(v) if v.len() > 64 => format!("{} bytes", v.len()),
            v if array_len(v) > 32 => format!("{} values", array_len(v)),
            _ => f.display_value().with_unit(&e).to_string(),
        };
        if matches!(f.value, Ev::Ascii(_)) || f.tag == Tag::UserComment || named.is_some() {
            // these can carry prompts; short ones are ordinary tags and stay out of the text list
            if val.len() > 200 || val.trim_start().starts_with(['{', '[']) || val.starts_with("prompt:") || val.starts_with("workflow:") || is_a1111(&val) {
                b.text.push((name.replace(' ', ""), val.trim_end_matches('\0').into()));
                continue;
            }
        }
        let s = match (f.ifd_num, f.tag.context()) {
            (In::THUMBNAIL, _) => &mut thumb,
            (_, exif::Context::Gps) => &mut gps,
            (_, exif::Context::Tiff) => &mut img,
            _ => &mut cam,
        };
        if !matches!(f.tag, Tag::GPSLatitudeRef | Tag::GPSLongitudeRef) {
            s.add(name, val); // the hemisphere is part of the value already
        }
    }
    if let Some(p) = position(&e) {
        gps.rows.insert(0, ("Position".into(), p));
    }
    let any = !(img.rows.is_empty() && cam.rows.is_empty() && gps.rows.is_empty());
    for s in [cam, img, gps, thumb] {
        push(out, s);
    }
    any
}
fn array_len(v: &Ev) -> usize {
    match v {
        Ev::Short(v) => v.len(),
        Ev::Long(v) => v.len(),
        Ev::Rational(v) => v.len(),
        Ev::SRational(v) => v.len(),
        _ => 0,
    }
}
/// Decimal degrees, ready to paste into a map.
fn position(e: &exif::Exif) -> Option<String> {
    let get = |t: Tag, r: Tag, neg: u8| {
        let Ev::Rational(v) = &e.get_field(t, In::PRIMARY)?.value else { return None };
        let [d, m, s] = v.get(..3)?.try_into().ok()?;
        let x = [d, m, s].map(|q: exif::Rational| q.to_f64());
        let x = x[0] + x[1] / 60. + if x[2].is_finite() { x[2] / 3600. } else { 0. };
        let Ev::Ascii(h) = &e.get_field(r, In::PRIMARY)?.value else { return None };
        x.is_finite().then(|| if h.first().and_then(|h| h.first()) == Some(&neg) { -x } else { x })
    };
    let lat = get(Tag::GPSLatitude, Tag::GPSLatitudeRef, b'S')?;
    let lon = get(Tag::GPSLongitude, Tag::GPSLongitudeRef, b'W')?;
    Some(format!("{lat:.6}, {lon:.6}"))
}

// ---- XMP, IPTC, ICC --------------------------------------------------------

fn xmp(s: &str, out: &mut Vec<Section>, texts: &mut Vec<(String, String)>) {
    let s = s.trim_matches(|c: char| c == '\0' || c == '\u{feff}' || c.is_whitespace());
    let Ok(doc) = roxmltree::Document::parse(s) else { return };
    const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
    let mut sec = Section::new("XMP");
    fn walk(n: roxmltree::Node, path: &str, depth: usize, sec: &mut Section) {
        if depth > 24 {
            return;
        }
        for a in n.attributes().filter(|a| a.namespace() != Some(RDF) && a.namespace() != Some("http://www.w3.org/XML/1998/namespace")) {
            sec.add(join(path, &spaced(&cap(a.name()))), a.value());
        }
        for c in n.children().filter(|c| c.is_element()) {
            let rdf = c.tag_name().namespace() == Some(RDF);
            let name = c.tag_name().name();
            if rdf && matches!(name, "Bag" | "Seq" | "Alt") {
                let li: Vec<_> = c.children().filter(|x| x.is_element()).collect();
                if li.iter().all(|x| !x.children().any(|y| y.is_element()) && x.text().is_some()) {
                    sec.add(path, li.iter().filter_map(|x| x.text()).map(str::trim).collect::<Vec<_>>().join(", "));
                } else {
                    for (i, x) in li.iter().enumerate() {
                        walk(*x, &format!("{path} {}", i + 1), depth + 1, sec);
                    }
                }
                continue;
            }
            let p = if rdf { path.to_string() } else { join(path, &spaced(&cap(name))) };
            if !c.children().any(|x| x.is_element()) {
                sec.add(p.clone(), c.text().unwrap_or_default());
            }
            walk(c, &p, depth + 1, sec);
        }
    }
    fn join(a: &str, b: &str) -> String {
        if a.is_empty() { b.into() } else { format!("{a} / {b}") }
    }
    fn cap(s: &str) -> String {
        let mut c = s.chars();
        c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
    }
    if let Some(r) = doc.descendants().find(|n| n.has_tag_name((RDF, "RDF"))) {
        for d in r.children().filter(|n| n.is_element()) {
            walk(d, "", 0, &mut sec);
        }
    }
    let (gen, plain): (Vec<_>, Vec<_>) = sec.rows.into_iter().partition(|(_, v)| is_a1111(v) || v.trim_start().starts_with('{') && v.len() > 40);
    texts.extend(gen);
    sec.rows = plain;
    push(out, sec);
}

fn iptc(d: &[u8], out: &mut Vec<Section>) {
    const NAMES: &[(u8, &str)] = &[
        (5, "Title"), (7, "Edit Status"), (10, "Urgency"), (15, "Category"), (20, "Supplemental Category"), (25, "Keywords"),
        (40, "Instructions"), (55, "Date Created"), (60, "Time Created"), (62, "Digital Creation Date"), (63, "Digital Creation Time"),
        (65, "Program"), (80, "By-line"), (85, "By-line Title"), (90, "City"), (92, "Sub-location"), (95, "Province / State"),
        (100, "Country Code"), (101, "Country"), (103, "Transmission Reference"), (105, "Headline"), (110, "Credit"), (115, "Source"),
        (116, "Copyright"), (118, "Contact"), (120, "Caption"), (122, "Caption Writer"),
    ];
    let mut s = Section::new("IPTC");
    let mut i = 0;
    while d.get(i) == Some(&0x1C) {
        let (Some(&rec), Some(&set), Some(n)) = (d.get(i + 1), d.get(i + 2), be16(d, i + 3)) else { break };
        let Some(c) = d.get(i + 5..i + 5 + n) else { break };
        if rec == 2 && set != 0 {
            let name = NAMES.iter().find(|x| x.0 == set).map_or(format!("Dataset 2:{set}"), |x| x.1.into());
            match s.rows.iter_mut().find(|r| r.0 == name) {
                Some(r) => r.1 += &format!(", {}", text(c)),
                None => s.add(name, text(c)),
            }
        }
        i += 5 + n;
    }
    push(out, s);
}

fn icc(d: &[u8], out: &mut Vec<Section>) {
    if d.len() < 132 {
        return;
    }
    let mut s = Section::new("Colour profile (ICC)");
    let tag = |t: &[u8; 4]| crate::decode::profile_text(d, t).unwrap_or_default();
    s.add("Profile", tag(b"desc"));
    s.add("Version", format!("{}.{}", d[8], d[9] >> 4));
    let class = match &d[12..16] {
        b"mntr" => "Display",
        b"scnr" => "Input",
        b"prtr" => "Output",
        b"spac" => "Colour space",
        _ => "Other",
    };
    s.add("Class", class);
    s.add("Colour space", latin1(&d[16..20]));
    s.add("Connection space", latin1(&d[20..24]));
    let t: Vec<usize> = (0..6).filter_map(|i| be16(d, 24 + i * 2)).collect();
    if t[0] > 0 {
        s.add("Created", format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t[0], t[1], t[2], t[3], t[4], t[5]));
    }
    s.add("Creator", latin1(&d[80..84]));
    s.add("Copyright", tag(b"cprt"));
    push(out, s);
}

// ---- AI generation settings ------------------------------------------------

fn generation(texts: &[(String, String)], path: &Path) -> Vec<Section> {
    let find = |k: &str| texts.iter().find(|t| t.0.eq_ignore_ascii_case(k)).map(|t| t.1.as_str());
    // AuraCore also writes a short "parameters" entry, so its own one goes first
    if let Some(o) = find("auracore").and_then(object) {
        return auracore(&o);
    }
    if let Some(t) = texts.iter().map(|t| t.1.as_str()).find(|t| is_a1111(t)) {
        let mut v = vec![a1111(t)];
        // some ComfyUI nodes save both forms
        if let Some(g) = find("prompt").and_then(object).filter(is_graph) {
            v.extend(comfy(&g).into_iter().skip(1));
        }
        return v;
    }
    // PNG "prompt" / "workflow"; in WebP they sit in EXIF fields as "prompt:{...}"
    let tagged = |k: &str| {
        find(k).and_then(object).or_else(|| texts.iter().find_map(|t| t.1.trim_start().strip_prefix(k)?.strip_prefix(':').and_then(object)))
    };
    let graph = tagged("prompt").or_else(|| texts.iter().filter_map(|t| object(&t.1)).find_map(|o| {
        if is_graph(&o) { Some(o) } else { o.get("prompt").and_then(|p| p.as_object().cloned().or_else(|| object(p.as_str()?))) }
    }));
    if let Some(g) = graph.filter(is_graph) {
        return comfy(&g);
    }
    let flow = tagged("workflow").or_else(|| texts.iter().filter_map(|t| object(&t.1)).find(|o| o.get("nodes").is_some_and(Value::is_array)));
    if let Some(v) = flow.and_then(|w| comfy_workflow(&w)) {
        return vec![v];
    }
    let side = std::fs::metadata(path.with_extension("json")).ok().filter(|m| m.len() < 32 << 20);
    if let Some(o) = side.and_then(|_| std::fs::read_to_string(path.with_extension("json")).ok()).and_then(|t| object(&t)) {
        if o.get("app").and_then(Value::as_str) == Some("AuraCore") {
            return auracore(&o);
        }
    }
    vec![]
}

fn object(s: &str) -> Option<Map<String, Value>> {
    let s = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    if !s.starts_with('{') {
        return None;
    }
    let v = serde_json::from_str(s).ok().or_else(|| {
        // Python writes NaN and Infinity, which JSON does not have
        let mut t = s.to_string();
        for w in ["-Infinity", "Infinity", "NaN"] {
            for p in [": ", ":", "[", ", ", ","] {
                t = t.replace(&format!("{p}{w}"), &format!("{p}null"));
            }
        }
        serde_json::from_str(&t).ok()
    })?;
    match v {
        Value::Object(o) => Some(o),
        _ => None,
    }
}
fn base(s: &str) -> &str {
    s.rsplit(['/', '\\']).next().unwrap_or(s)
}
fn plain(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_f64() {
            // 0.30000000000000004 and friends
            Some(f) if n.is_f64() => ((f * 1e6).round() / 1e6).to_string(),
            _ => n.to_string(),
        },
        Value::Bool(b) => if *b { "Yes" } else { "No" }.into(),
        Value::Array(a) => a.iter().map(plain).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", "),
        Value::Object(o) => {
            o.iter().map(|(k, v)| (k, plain(v))).filter(|x| !x.1.is_empty()).map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join(", ")
        }
    }
}
fn label(k: &str) -> String {
    let k = k.replace('_', " ");
    let mut c = k.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

pub fn is_a1111(s: &str) -> bool {
    !s.trim_start().starts_with('{')
        && s.match_indices("Steps: ").any(|(i, m)| s[i + m.len()..].starts_with(|c: char| c.is_ascii_digit()))
}

fn a1111(raw: &str) -> Section {
    let t = raw.replace("\r\n", "\n");
    let lines: Vec<&str> = t.trim_matches(|c: char| c == '\0' || c.is_whitespace()).lines().collect();
    let at = lines.iter().rposition(|l| l.trim_start().starts_with("Steps: ")).or(lines.iter().rposition(|l| l.contains("Steps: "))).unwrap_or(lines.len());
    let head = &lines[..at];
    let neg = head.iter().position(|l| l.starts_with("Negative prompt:")).unwrap_or(head.len());
    let mut s = Section::new("Automatic1111");
    let prompt = head[..neg].join("\n");
    s.add("Prompt", &prompt);
    s.add("Negative", head[neg..].join("\n").trim_start_matches("Negative prompt:"));
    let pairs = a1111_pairs(&lines[at.min(lines.len())..].join(", "));
    let get = |k: &str| pairs.iter().find(|p| p.0 == k).map(|p| p.1.clone()).unwrap_or_default();
    s.add("Model", get("Model"));
    let mut loras: Vec<String> = vec![];
    for part in prompt.split("<lora:").skip(1) {
        if let Some((tag, _)) = part.split_once('>') {
            let mut p = tag.split(':');
            let (n, w) = (p.next().unwrap_or(""), p.next().unwrap_or("1"));
            loras.push(format!("{n} ({w})"));
        }
    }
    s.add("LoRAs", loras.join("\n"));
    for (k, v) in pairs {
        if k != "Model" {
            s.add(k, v);
        }
    }
    s
}
/// "Steps: 20, Lora hashes: "a: 1, b: 2", Size: 512x512" with quoted and bracketed values.
fn a1111_pairs(s: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    let mut rest = s;
    while let Some((k, v)) = rest.trim_start_matches([' ', ',']).split_once(':') {
        let v = v.trim_start();
        let (mut depth, mut quoted, mut esc, mut end) = (0i32, false, false, v.len());
        for (i, c) in v.char_indices() {
            if esc {
                esc = false;
                continue;
            }
            match c {
                '\\' if quoted => esc = true,
                '"' => quoted = !quoted,
                '[' | '{' if !quoted => depth += 1,
                ']' | '}' if !quoted => depth -= 1,
                ',' if !quoted && depth <= 0 => {
                    end = i;
                    break;
                }
                _ => {}
            }
        }
        let val = v[..end].trim();
        let val = serde_json::from_str::<String>(val).unwrap_or_else(|_| val.trim_matches('"').to_string());
        out.push((k.trim().into(), val));
        rest = v.get(end..).unwrap_or("");
    }
    out
}

type Graph = Map<String, Value>;
fn is_graph(g: &Graph) -> bool {
    g.values().any(|n| n.get("class_type").is_some_and(Value::is_string))
}
fn link(v: &Value) -> Option<(String, u64)> {
    match v.as_array()?.as_slice() {
        [id, slot] => Some((id.as_str().map(Into::into).or_else(|| id.as_u64().map(|n| n.to_string()))?, slot.as_u64()?)),
        _ => None,
    }
}
fn class(n: &Value) -> String {
    n.get("class_type").and_then(Value::as_str).unwrap_or("").to_lowercase()
}
/// Follows a connection to the text that feeds it.
fn node_text(g: &Graph, v: &Value, depth: u32) -> String {
    if depth > 16 {
        return String::new();
    }
    if let Some(s) = v.as_str() {
        return s.trim().into();
    }
    let Some((id, slot)) = link(v) else { return String::new() };
    let Some(inp) = g.get(&id).and_then(|n| n.get("inputs")).and_then(Value::as_object) else { return String::new() };
    if class(&g[&id]).contains("zeroout") {
        return String::new();
    }
    // nodes such as ControlNetApply pass both prompts through, on outputs 0 and 1
    if inp.contains_key("positive") && inp.contains_key("negative") {
        return node_text(g, &inp[if slot == 1 { "negative" } else { "positive" }], depth + 1);
    }
    let mut parts: Vec<String> = vec![];
    for (k, v) in inp {
        let k = k.to_lowercase();
        let texty = ["text", "prompt", "string", "t5xxl", "clip_l", "clip_g", "conditioning", "value", "positive"].iter().any(|t| k.starts_with(t))
            || matches!(k.as_str(), "a" | "b");
        if texty {
            let t = node_text(g, v, depth + 1);
            if !t.is_empty() && !parts.contains(&t) {
                parts.push(t);
            }
        }
    }
    parts.join("\n")
}
/// Follows a connection to a plain value, looking for one of `keys` in the source node.
fn node_value(g: &Graph, v: Option<&Value>, keys: &[&str], depth: u32) -> Option<String> {
    let v = v?;
    if let Some((id, _)) = link(v) {
        let inp = g.get(&id)?.get("inputs")?;
        return (depth < 10).then(|| keys.iter().chain(&["value", "int", "float", "number"]).find_map(|k| node_value(g, inp.get(k), keys, depth + 1)))?;
    }
    if v.is_number() || v.is_string() { Some(plain(v)).filter(|s| !s.is_empty()) } else { None }
}

fn comfy(g: &Graph) -> Vec<Section> {
    let mut s = Section::new("ComfyUI");
    let nodes: Vec<(&String, String, &Map<String, Value>)> =
        g.iter().filter_map(|(id, n)| Some((id, class(n), n.get("inputs")?.as_object()?))).collect();
    let (mut pos, mut neg) = (vec![], vec![]);
    let mut params: Vec<(&str, String)> = vec![];
    let (mut models, mut vaes, mut encoders, mut loras) = (vec![], vec![], vec![], vec![]);
    fn once<T: PartialEq>(v: &mut Vec<T>, x: T) {
        if !v.contains(&x) {
            v.push(x);
        }
    }
    let str_of = |v: Option<&Value>| v.and_then(Value::as_str).filter(|s| !s.is_empty() && *s != "None").map(|s| base(s).to_string());
    for (_, c, i) in &nodes {
        let first = |keys: &[&str]| keys.iter().find_map(|k| i.get(*k));
        let sampler = c.contains("sampler") && !c.contains("select");
        if sampler || c.contains("guider") || c.contains("detailer") {
            for k in ["positive", "conditioning", "negative"] {
                let t = i.get(k).map(|v| node_text(g, v, 0)).unwrap_or_default();
                if !t.is_empty() {
                    once(if k == "negative" { &mut neg } else { &mut pos }, t);
                }
            }
        }
        if sampler || c.contains("guider") || c.contains("guidance") || c.contains("scheduler") || c.contains("detailer") || c.contains("modelsampling") {
            for (name, from, keys) in [
                ("Seed", &["seed", "noise_seed", "noise"][..], &["seed", "noise_seed"][..]),
                ("Steps", &["steps", "sigmas"], &["steps"]),
                ("CFG", &["cfg"], &["cfg"]),
                ("Guidance", &["guidance"], &["guidance"]),
                ("Sampler", &["sampler_name", "sampler"], &["sampler_name"]),
                ("Scheduler", &["scheduler", "sigmas"], &["scheduler"]),
                ("Denoise", &["denoise", "sigmas"], &["denoise"]),
                ("Shift", &["shift"], &["shift"]),
            ] {
                if let Some(v) = node_value(g, first(from), keys, 0) {
                    once(&mut params, (name, v));
                }
            }
        }
        if c.contains("loader") && !c.contains("lora") {
            for k in ["ckpt_name", "unet_name", "model_name", "diffusion_model", "gguf_name"] {
                if let Some(m) = str_of(i.get(k)).filter(|_| !["upscale", "clip", "vae", "controlnet"].iter().any(|x| c.contains(x))) {
                    once(&mut models, m);
                }
            }
            if let Some(v) = str_of(i.get("vae_name")) {
                once(&mut vaes, v);
            }
            for (k, v) in i.iter().filter(|(k, _)| k.starts_with("clip_name")) {
                let _ = k;
                if let Some(v) = str_of(Some(v)) {
                    once(&mut encoders, v);
                }
            }
        }
        if c.contains("lora") {
            if let Some(n) = str_of(i.get("lora_name")) {
                let w = node_value(g, first(&["strength_model", "strength"]), &[], 0).unwrap_or("1".into());
                once(&mut loras, format!("{n} ({w})"));
            }
            // rgthree's Power Lora Loader: lora_1: {on, lora, strength}
            for o in i.values().filter_map(Value::as_object).filter(|o| o.get("on") != Some(&Value::Bool(false))) {
                if let Some(n) = str_of(o.get("lora")) {
                    once(&mut loras, format!("{n} ({})", o.get("strength").map(plain).unwrap_or("1".into())));
                }
            }
        }
        if c.contains("empty") && c.contains("latent") {
            if let (Some(w), Some(h)) = (node_value(g, i.get("width"), &["width"], 0), node_value(g, i.get("height"), &["height"], 0)) {
                once(&mut params, ("Latent size", format!("{w} x {h}")));
            }
        }
    }
    if pos.is_empty() {
        for (id, _, i) in nodes.iter().filter(|n| n.1.contains("textencode")) {
            let title = g[*id].pointer("/_meta/title").and_then(Value::as_str).unwrap_or("").to_lowercase();
            let t = i.iter().filter(|(k, _)| k.as_str() != "clip").map(|(_, v)| node_text(g, v, 0)).find(|t| !t.is_empty());
            if let Some(t) = t.filter(|t| !neg.contains(t)) {
                once(if title.contains("neg") { &mut neg } else { &mut pos }, t);
            }
        }
    }
    s.add("Prompt", pos.join("\n\n"));
    s.add("Negative", neg.join("\n\n"));
    s.add("Model", models.join("\n"));
    s.add("LoRAs", loras.join("\n"));
    s.add("VAE", vaes.join("\n"));
    s.add("Text encoder", encoders.join("\n"));
    let mut names: Vec<&str> = vec![];
    params.iter().for_each(|p| once(&mut names, p.0));
    for n in names {
        // several samplers: every value, in graph order
        s.add(n, params.iter().filter(|p| p.0 == n).map(|p| p.1.as_str()).collect::<Vec<_>>().join(", "));
    }
    s.add("Nodes", nodes.len().to_string());
    let mut all = Section::closed("ComfyUI nodes");
    for (id, _, i) in &nodes {
        let n = &g[*id];
        let class = n["class_type"].as_str().unwrap_or("?");
        let v: Vec<String> = i.iter().filter(|(_, v)| link(v).is_none()).map(|(k, v)| format!("{k}: {}", plain(v))).collect();
        all.add(format!("{class} #{id}"), if v.is_empty() { "(connections only)".into() } else { v.join("\n") });
    }
    vec![s, all]
}

/// Only the editor's own save is there: its widget values have no names.
fn comfy_workflow(w: &Graph) -> Option<Section> {
    let nodes = w.get("nodes")?.as_array()?;
    let mut s = Section::new("ComfyUI (workflow only)");
    let mut by = |name: &str, t: &str| {
        let v: Vec<String> = nodes
            .iter()
            .filter(|n| n.get("type").and_then(Value::as_str).unwrap_or("").to_lowercase().contains(t))
            .filter_map(|n| n.get("widgets_values")?.get(0)?.as_str().map(|x| x.trim().to_string()))
            .filter(|x| !x.is_empty())
            .collect();
        s.add(name, v.join("\n\n"));
    };
    by("Prompts", "textencode");
    by("Model", "checkpointloader");
    by("Model", "unetloader");
    by("LoRAs", "loraloader");
    by("VAE", "vaeloader");
    s.add("Nodes", nodes.len().to_string());
    Some(s)
}

fn auracore(o: &Graph) -> Vec<Section> {
    let mut s = Section::new("AuraCore");
    let mut used = vec!["app"];
    let mut take = |k: &'static str| {
        used.push(k);
        o.get(k).map(plain).unwrap_or_default()
    };
    s.add("Made by", label(&take("kind")));
    s.add("Prompt", take("prompt"));
    s.add("Typed prompt", take("magic_prompt_source"));
    let neg = [take("negative_prompt"), take("negative")];
    s.add("Negative", neg.iter().find(|n| !n.is_empty()).cloned().unwrap_or_default());
    let set = o.get("model_set").and_then(Value::as_object);
    let named = [take("model"), take("model_name")];
    let model = set.and_then(|m| m.get("name")).map(plain);
    s.add("Model", model.or(named.into_iter().find(|m| !m.is_empty())).unwrap_or_default());
    if let Some(m) = set {
        let family = m.get("family").map(|f| f.get("name").or(f.get("label")).or(f.get("id")).unwrap_or(f)).map(plain);
        s.add("Family", family.unwrap_or_default());
        s.add("Variant", m.get("variant").map(plain).unwrap_or_default());
        for (k, v) in m.get("files").and_then(Value::as_object).into_iter().flatten() {
            s.add(if k == "vae" { "VAE".into() } else { label(k) }, base(&plain(v)));
        }
    }
    let loras = o.get("loras").and_then(Value::as_array).into_iter().flatten().filter(|l| l.get("enabled") != Some(&Value::Bool(false)));
    let loras: Vec<String> = loras
        .filter_map(|l| {
            let n = plain(l.get("name").or(l.get("path"))?);
            let n = base(&n).trim_end_matches(".safetensors").to_string();
            Some(l.get("strength").map_or(n.clone(), |w| format!("{n} ({})", plain(w))))
        })
        .collect();
    s.add("LoRAs", loras.join("\n"));
    for (k, n) in [("seed", "Seed"), ("steps", "Steps"), ("cfg", "CFG"), ("sampler", "Sampler"), ("scheduler", "Scheduler"), ("shift", "Shift"), ("denoise", "Denoise")] {
        s.add(n, take(k));
    }
    let (w, h) = (take("width"), take("height"));
    s.add("Size", if w.is_empty() || h.is_empty() { String::new() } else { format!("{w} x {h}") });
    s.add("Upscaler", take("upscaler"));
    s.add("Upscaled by", take("upscale_by"));
    s.add("Created", take("created").replace('T', " "));
    used.extend(["model_set", "loras"]);
    let mut more = Section::closed("AuraCore details");
    for (k, v) in o.iter().filter(|(k, _)| !used.contains(&k.as_str())) {
        more.add(label(k), plain(v));
    }
    let mut v = vec![s];
    push(&mut v, more);
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    fn val<'a>(s: &'a Section, k: &str) -> &'a str {
        s.rows.iter().find(|r| r.0 == k).map_or("", |r| &r.1)
    }
    fn gen(t: &[(&str, &str)]) -> Vec<Section> {
        generation(&t.iter().map(|x| (x.0.into(), x.1.into())).collect::<Vec<_>>(), Path::new("none.png"))
    }
    #[test]
    fn a1111_prompt_params_and_quotes() {
        let t = "a cat, Steps in snow <lora:fur:0.8>\nsecond line\nNegative prompt: bad,\nugly\nSteps: 20, Sampler: DPM++ 2M, CFG scale: 7, Seed: 5, Size: 512x768, Model: dream, Lora hashes: \"fur: ab, x: cd\", Hashes: {\"a\": \"b,c\"}, Version: v1.9";
        let s = &gen(&[("parameters", t)])[0];
        assert_eq!(val(s, "Prompt"), "a cat, Steps in snow <lora:fur:0.8>\nsecond line");
        assert_eq!(val(s, "Negative"), "bad,\nugly");
        assert_eq!((val(s, "Model"), val(s, "LoRAs"), val(s, "Size")), ("dream", "fur (0.8)", "512x768"));
        assert_eq!((val(s, "Lora hashes"), val(s, "Version")), ("fur: ab, x: cd", "v1.9"));
        assert!(!is_a1111("Steps: to follow"));
    }
    #[test]
    fn comfy_basic_and_custom_sampler_graphs() {
        let t = r#"{"3":{"class_type":"KSampler","inputs":{"seed":["9",0],"steps":20,"cfg":7.5,"sampler_name":"euler","scheduler":"normal","denoise":1.0,"model":["10",0],"positive":["11",0],"negative":["11",1]}},
          "4":{"class_type":"CheckpointLoaderSimple","inputs":{"ckpt_name":"sd\\dream.safetensors"}},
          "6":{"class_type":"CLIPTextEncode","inputs":{"text":["8",0],"clip":["4",1]}},"7":{"class_type":"CLIPTextEncode","inputs":{"text":"ugly","clip":["4",1]}},
          "8":{"class_type":"StringConcatenate","inputs":{"string_a":"a cat","string_b":"in snow"},"is_changed":NaN},"9":{"class_type":"PrimitiveInt","inputs":{"value":42}},
          "10":{"class_type":"LoraLoader","inputs":{"lora_name":"fur.safetensors","strength_model":0.8,"model":["4",0]}},
          "11":{"class_type":"ControlNetApplyAdvanced","inputs":{"positive":["6",0],"negative":["7",0],"strength":1}}}"#;
        let v = gen(&[("workflow", "{}"), ("prompt", t)]);
        let s = &v[0];
        assert_eq!((val(s, "Prompt"), val(s, "Negative")), ("a cat\nin snow", "ugly"));
        assert_eq!((val(s, "Seed"), val(s, "CFG"), val(s, "Model"), val(s, "LoRAs")), ("42", "7.5", "dream.safetensors", "fur.safetensors (0.8)"));
        assert_eq!(v[1].rows.len(), 8);
        let flux = r#"prompt:{"1":{"class_type":"SamplerCustomAdvanced","inputs":{"noise":["2",0],"guider":["3",0],"sampler":["4",0],"sigmas":["5",0]}},
          "2":{"class_type":"RandomNoise","inputs":{"noise_seed":7}},"3":{"class_type":"BasicGuider","inputs":{"conditioning":["6",0]}},
          "4":{"class_type":"KSamplerSelect","inputs":{"sampler_name":"euler"}},"5":{"class_type":"BasicScheduler","inputs":{"scheduler":"simple","steps":28,"denoise":1}},
          "6":{"class_type":"FluxGuidance","inputs":{"guidance":3.5,"conditioning":["7",0]}},"7":{"class_type":"CLIPTextEncode","inputs":{"text":"a dog"}},
          "8":{"class_type":"UNETLoader","inputs":{"unet_name":"flux.safetensors"}}}"#;
        let s = &gen(&[("Model", flux)])[0];
        assert_eq!((val(s, "Prompt"), val(s, "Seed"), val(s, "Steps"), val(s, "Sampler")), ("a dog", "7", "28", "euler"));
        assert_eq!((val(s, "Guidance"), val(s, "Scheduler"), val(s, "Model")), ("3.5", "simple", "flux.safetensors"));
    }
    #[test]
    fn auracore_wins_over_its_own_parameters_chunk() {
        let t = r#"{"app":"AuraCore","kind":"text_to_image","prompt":"a fox","negative_prompt":"","model_set":{"name":"Flux · Q8","family":"flux","files":{"diffusion_model":"D:\\m\\flux.gguf","vae":"ae.safetensors"}},
          "loras":[{"path":"l/ink.safetensors","strength":0.7}],"seed":9,"steps":8,"cfg":1.0,"width":1024,"height":768,"memory_mode":"balanced","created":"2026-12-01T10:00:00"}"#;
        let v = gen(&[("parameters", r#"{"prompt":"a fox","seed":9}"#), ("auracore", t)]);
        let s = &v[0];
        assert_eq!((s.title.as_str(), val(s, "Made by"), val(s, "Prompt"), val(s, "Model")), ("AuraCore", "Text to image", "a fox", "Flux · Q8"));
        assert_eq!((val(s, "Diffusion model"), val(s, "LoRAs"), val(s, "CFG"), val(s, "Size")), ("flux.gguf", "ink (0.7)", "1", "1024 x 768"));
        assert_eq!(v[1].rows, [("Memory mode".to_string(), "balanced".to_string())]);
    }
    #[test]
    fn cut_off_and_random_files_never_panic() {
        let mut x = 1u32;
        for head in [&b"\x89PNG\r\n\x1a\n"[..], b"\xff\xd8\xff\xe1", b"RIFF\0\0\0\0WEBP", b"GIF89a", b"II*\0", b"\0\0\0\x18ftypheic"] {
            for n in 0..400usize {
                let mut d = head.to_vec();
                for _ in 0..n {
                    x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                    d.push(if x >> 30 == 0 { 0xFF } else { (x >> 24) as u8 });
                }
                read(Path::new("none"), &d);
            }
        }
    }
    #[test]
    fn user_comment_byte_orders() {
        for be in [true, false] {
            let mut b = b"UNICODE\0".to_vec();
            b.extend("a cat é".encode_utf16().flat_map(|u| if be { u.to_be_bytes() } else { u.to_le_bytes() }));
            assert_eq!(user_comment(&b), "a cat é");
        }
        assert_eq!(spaced("GPSImgDirection"), "GPS Img Direction");
        assert_eq!(spaced("FNumber"), "F Number");
    }
}

//! Direct3D 11 / Direct2D drawing.
use crate::decode::{es, Decoded, Pixels, Res};
use crate::geom::{Orient, R};
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows_numerics::*;

const MAX_TEX: u32 = 16384;
const TILE: u32 = 8192;
const FMT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;

pub fn rgb(c: u32) -> D2D1_COLOR_F {
    rgba(c, 1.0)
}
pub fn rgba(c: u32, a: f32) -> D2D1_COLOR_F {
    let f = |s: u32| ((c >> s) & 255) as f32 / 255.;
    D2D1_COLOR_F { r: f(16), g: f(8), b: f(0), a }
}
fn rect(r: R) -> D2D_RECT_F {
    D2D_RECT_F { left: r.l, top: r.t, right: r.r, bottom: r.b }
}

/// The free-threaded part of the GPU device, used by workers to upload textures.
#[derive(Clone)]
pub struct Device {
    pub d3d: ID3D11Device,
    pub gen: u32,
}
// SAFETY: ID3D11Device is documented as free-threaded.
unsafe impl Send for Device {}

/// Everything the UI thread needs, made on another thread while the window is shown.
pub struct NewDevice(pub Device, pub ID3D11DeviceContext);
// SAFETY: the context is handed over once, before anything has used it.
unsafe impl Send for NewDevice {}

pub struct Tile {
    tex: ID3D11Texture2D,
    // area this tile covers, and the area its texture holds (with a border), in level pixels
    cover: R,
    hold: R,
}
pub struct Level {
    pub w: u32,
    pub h: u32,
    tiles: Vec<Tile>,
}
pub struct Image {
    pub w: u32,
    pub h: u32,
    pub orient: Orient,
    pub levels: Vec<Level>,
    pub alpha: bool,
    pub hist: Box<[[u32; 256]; 3]>,
    pub format: &'static str,
    pub animated: bool,
    pub bytes: usize,
}
// SAFETY: only holds textures (free-threaded refcounts), handed over to the UI thread once.
unsafe impl Send for Image {}

impl Device {
    fn texture(&self, p: &Pixels, x: u32, y: u32, w: u32, h: u32) -> Res<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: FMT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: p.data[(y as usize * p.w as usize + x as usize) * 4..].as_ptr() as _,
            SysMemPitch: p.w * 4,
            SysMemSlicePitch: 0,
        };
        let mut t = None;
        unsafe { self.d3d.CreateTexture2D(&desc, Some(&init), Some(&mut t)).map_err(es)? };
        t.ok_or("no texture".into())
    }
    pub fn level(&self, p: &Pixels) -> Res<Level> {
        let mut tiles = vec![];
        let step = if p.w.max(p.h) <= MAX_TEX { MAX_TEX } else { TILE };
        for y in (0..p.h).step_by(step as usize) {
            for x in (0..p.w).step_by(step as usize) {
                let (r, b) = ((x + step).min(p.w), (y + step).min(p.h));
                let (hl, ht) = (x.saturating_sub(4), y.saturating_sub(4));
                let (hr, hb) = ((r + 4).min(p.w), (b + 4).min(p.h));
                let f = |a: u32, b: u32, c: u32, d: u32| R::new(a as f32, b as f32, c as f32, d as f32);
                tiles.push(Tile {
                    tex: self.texture(p, hl, ht, hr - hl, hb - ht)?,
                    cover: f(x, y, r, b),
                    hold: f(hl, ht, hr, hb),
                });
            }
        }
        Ok(Level { w: p.w, h: p.h, tiles })
    }
    pub fn upload(&self, d: Decoded) -> Res<Image> {
        let levels = d.levels.iter().map(|l| self.level(l)).collect::<Res<Vec<_>>>()?;
        Ok(Image {
            w: d.w,
            h: d.h,
            orient: d.orient,
            bytes: d.levels.iter().map(|l| l.data.len()).sum(),
            levels,
            alpha: d.alpha,
            hist: d.hist,
            format: d.format,
            animated: d.animated,
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Align {
    Left,
    Center,
}
#[derive(Clone, Copy, PartialEq)]
pub enum Font {
    Text,
    Small,
    Icon,
    IconSmall,
    Big,
}

pub struct Gfx {
    pub dev: Device,
    ctx: ID3D11DeviceContext,
    swap: IDXGISwapChain1,
    pub dc: ID2D1DeviceContext,
    brush: ID2D1SolidColorBrush,
    checker: ID2D1BitmapBrush1,
    fonts: Vec<IDWriteTextFormat>,
    dwrite: IDWriteFactory,
    staging: ID3D11Texture2D,
    pub size: (u32, u32),
}

static GEN: AtomicU32 = AtomicU32::new(0);

impl Gfx {
    pub fn device() -> Result<NewDevice> {
        unsafe {
            let (mut dev, mut ctx) = (None, None);
            let mut r = Ok(());
            for kind in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
                r = D3D11CreateDevice(
                    None,
                    kind,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                );
                if r.is_ok() {
                    break;
                }
            }
            r?;
            Ok(NewDevice(Device { d3d: dev.unwrap(), gen: GEN.fetch_add(1, SeqCst) + 1 }, ctx.unwrap()))
        }
    }
    pub fn new(hwnd: HWND, NewDevice(dev, ctx): NewDevice, size: (u32, u32), ui: f32) -> Result<Self> {
        unsafe {
            let dxgi: IDXGIDevice1 = dev.d3d.cast()?;
            dxgi.SetMaximumFrameLatency(1)?;
            let fac: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let size = (size.0.max(1), size.1.max(1));
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: size.0,
                Height: size.1,
                Format: FMT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let swap = fac.CreateSwapChainForHwnd(&dev.d3d, hwnd, &desc, None, None)?;
            fac.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            let d2d: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dc = d2d.CreateDevice(&dxgi)?.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let brush = dc.CreateSolidColorBrush(&rgb(0), None)?;
            let mut px = vec![0u32; 256];
            for (i, p) in px.iter_mut().enumerate() {
                *p = if (i % 16 / 8 + i / 128) % 2 == 0 { 0xff3a3a3e } else { 0xff2a2a2d };
            }
            let props = D2D1_BITMAP_PROPERTIES1 { pixelFormat: pf(), dpiX: 96., dpiY: 96., ..Default::default() };
            let tile = dc.CreateBitmap(D2D_SIZE_U { width: 16, height: 16 }, Some(px.as_ptr() as _), 64, &props)?;
            let checker = dc.CreateBitmapBrush(
                &tile,
                Some(&D2D1_BITMAP_BRUSH_PROPERTIES1 {
                    extendModeX: D2D1_EXTEND_MODE_WRAP,
                    extendModeY: D2D1_EXTEND_MODE_WRAP,
                    interpolationMode: D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                }),
                None,
            )?;
            let sd = D3D11_TEXTURE2D_DESC {
                Width: 1,
                Height: 1,
                MipLevels: 1,
                ArraySize: 1,
                Format: FMT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let mut staging = None;
            dev.d3d.CreateTexture2D(&sd, None, Some(&mut staging))?;
            let dwrite = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let mut g = Self {
                dev,
                ctx,
                swap,
                dc,
                brush,
                checker,
                fonts: vec![],
                dwrite,
                staging: staging.unwrap(),
                size,
            };
            g.set_ui_scale(ui)?;
            g.target()?;
            Ok(g)
        }
    }
    pub fn set_ui_scale(&mut self, s: f32) -> Result<()> {
        unsafe {
            let mut fonts = None;
            self.dwrite.GetSystemFontCollection(&mut fonts, false)?;
            let (mut i, mut found) = (0, BOOL(0));
            fonts.unwrap().FindFamilyName(w!("Segoe Fluent Icons"), &mut i, &mut found)?;
            let icon = if found.as_bool() { w!("Segoe Fluent Icons") } else { w!("Segoe MDL2 Assets") };
            self.fonts.clear();
            for (name, px) in [(w!("Segoe UI"), 13.), (w!("Segoe UI"), 12.), (icon, 16.), (icon, 10.), (w!("Segoe UI"), 20.)] {
                let f = self.dwrite.CreateTextFormat(
                    name,
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    px * s,
                    w!("en-us"),
                )?;
                f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                let e = self.dwrite.CreateEllipsisTrimmingSign(&f)?;
                f.SetTrimming(&DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() }, &e)?;
                self.fonts.push(f);
            }
            Ok(())
        }
    }
    fn target(&self) -> Result<()> {
        unsafe {
            let s: IDXGISurface = self.swap.GetBuffer(0)?;
            let p = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: FMT, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                dpiX: 96.,
                dpiY: 96.,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                ..Default::default()
            };
            let b = self.dc.CreateBitmapFromDxgiSurface(&s, Some(&p))?;
            self.dc.SetTarget(&b);
            Ok(())
        }
    }
    pub fn begin(&mut self, size: (u32, u32), bg: u32) -> Result<()> {
        unsafe {
            if size != self.size && size.0 > 0 && size.1 > 0 {
                self.dc.SetTarget(None);
                self.swap.ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
                self.size = size;
                self.target()?;
            }
            self.dc.BeginDraw();
            self.dc.SetTransform(&Matrix3x2::identity());
            self.dc.Clear(Some(&rgb(bg)));
            // greyscale text: no colour fringes over photos
            self.dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            Ok(())
        }
    }
    pub fn end(&self) -> Result<()> {
        unsafe {
            self.dc.EndDraw(None, None)?;
            self.swap.Present(1, DXGI_PRESENT(0)).ok()
        }
    }
    fn color(&self, c: D2D1_COLOR_F) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&c) };
        &self.brush
    }
    pub fn fill(&self, r: R, c: D2D1_COLOR_F) {
        unsafe { self.dc.FillRectangle(&rect(r), self.color(c)) }
    }
    pub fn round(&self, r: R, rad: f32, c: D2D1_COLOR_F) {
        let rr = D2D1_ROUNDED_RECT { rect: rect(r), radiusX: rad, radiusY: rad };
        unsafe { self.dc.FillRoundedRectangle(&rr, self.color(c)) }
    }
    pub fn frame(&self, r: R, rad: f32, width: f32, c: D2D1_COLOR_F) {
        let rr = D2D1_ROUNDED_RECT { rect: rect(r), radiusX: rad, radiusY: rad };
        unsafe { self.dc.DrawRoundedRectangle(&rr, self.color(c), width, None) }
    }
    pub fn text(&self, s: &str, font: Font, r: R, align: Align, c: D2D1_COLOR_F) {
        let t: Vec<u16> = s.encode_utf16().collect();
        let f = &self.fonts[font as usize];
        unsafe {
            let _ = f.SetTextAlignment(match align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
            });
            self.dc.DrawText(&t, f, &rect(r), self.color(c), D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
        }
    }
    pub fn text_width(&self, s: &str, font: Font) -> f32 {
        let t: Vec<u16> = s.encode_utf16().collect();
        unsafe {
            let Ok(l) = self.dwrite.CreateTextLayout(&t, &self.fonts[font as usize], 1e5, 100.) else { return 0. };
            let mut m = DWRITE_TEXT_METRICS::default();
            let _ = l.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
            let _ = l.GetMetrics(&mut m);
            m.widthIncludingTrailingWhitespace
        }
    }
    /// Wrapped text of a fixed width, and its height.
    pub fn block(&self, s: &str, font: Font, w: f32) -> Option<(IDWriteTextLayout, f32)> {
        let t: Vec<u16> = s.encode_utf16().collect();
        unsafe {
            let l = self.dwrite.CreateTextLayout(&t, &self.fonts[font as usize], w.max(1.), 1e6).ok()?;
            l.SetWordWrapping(DWRITE_WORD_WRAPPING_EMERGENCY_BREAK).ok()?;
            l.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING).ok()?;
            l.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR).ok()?;
            let mut m = DWRITE_TEXT_METRICS::default();
            l.GetMetrics(&mut m).ok()?;
            Some((l, m.height))
        }
    }
    pub fn draw_block(&self, l: &IDWriteTextLayout, x: f32, y: f32, c: D2D1_COLOR_F) {
        unsafe { self.dc.DrawTextLayout(Vector2 { X: x, Y: y }, l, self.color(c), D2D1_DRAW_TEXT_OPTIONS_NONE) }
    }
    pub fn clip(&self, r: R) {
        unsafe { self.dc.PushAxisAlignedClip(&rect(r), D2D1_ANTIALIAS_MODE_ALIASED) }
    }
    pub fn unclip(&self) {
        unsafe { self.dc.PopAxisAlignedClip() }
    }
    pub fn mirrored(&self, r: R, f: impl FnOnce()) {
        let (cx, _) = r.center();
        unsafe {
            self.dc.SetTransform(&Matrix3x2 { M11: -1., M12: 0., M21: 0., M22: 1., M31: 2. * cx, M32: 0. });
            f();
            self.dc.SetTransform(&Matrix3x2::identity());
        }
    }
    pub fn bitmap(&self, p: &Pixels) -> Option<ID2D1Bitmap1> {
        let props = D2D1_BITMAP_PROPERTIES1 { pixelFormat: pf(), dpiX: 96., dpiY: 96., ..Default::default() };
        let size = D2D_SIZE_U { width: p.w, height: p.h };
        unsafe { self.dc.CreateBitmap(size, Some(p.data.as_ptr() as _), p.w * 4, &props).ok() }
    }
    /// Draws a bitmap cropped to fill `r`.
    pub fn cover(&self, b: &ID2D1Bitmap1, r: R) {
        unsafe {
            let s = b.GetSize();
            let k = (r.w() / s.width).max(r.h() / s.height);
            let (w, h) = (r.w() / k, r.h() / k);
            let (x, y) = ((s.width - w) / 2., (s.height - h) / 2.);
            let src = rect(R::new(x, y, x + w, y + h));
            self.dc.DrawBitmap(b, Some(&rect(r)), 1., D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, Some(&src), None);
        }
    }
    /// Draws the image with its upright top-left corner at (ox, oy).
    #[allow(clippy::too_many_arguments)]
    pub fn image(&self, im: &Image, orient: Orient, scale: f32, ox: f32, oy: f32, area: R, settled: bool) -> Result<()> {
        // smallest level that still has at least one texel per screen pixel
        let l = im.levels.iter().rev().find(|l| l.w as f32 >= im.w as f32 * scale * 0.999).unwrap_or(&im.levels[0]);
        self.frame_image(im, l, orient, scale, ox, oy, area, settled)
    }
    /// Same, with the pixels taken from `l` (a size level, or an animation frame).
    #[allow(clippy::too_many_arguments)]
    pub fn frame_image(&self, im: &Image, l: &Level, orient: Orient, scale: f32, ox: f32, oy: f32, area: R, settled: bool) -> Result<()> {
        unsafe {
            let (uw, uh) = orient.size(im.w, im.h);
            let out = R::new(ox, oy, ox + uw as f32 * scale, oy + uh as f32 * scale);
            let vis = R::new(out.l.max(area.l), out.t.max(area.t), out.r.min(area.r), out.b.min(area.b));
            self.clip(area);
            if im.alpha {
                self.dc.FillRectangle(&rect(vis), &self.checker);
            }
            let eff = im.w as f32 * scale / l.w as f32;
            let mode = if eff >= 3.99 || (eff - 1.).abs() < 1e-4 && settled {
                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR
            } else if settled {
                D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC
            } else {
                D2D1_INTERPOLATION_MODE_LINEAR
            };
            let (kx, ky) = (im.w as f32 / l.w as f32, im.h as f32 / l.h as f32);
            let m = Matrix3x2::scale(kx, ky)
                * orient.matrix(im.w as f32, im.h as f32)
                * Matrix3x2::scale(scale, scale)
                * Matrix3x2::translation(ox, oy);
            self.dc.SetTransform(&m);
            let tiled = l.tiles.len() > 1;
            if tiled {
                self.dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED);
            }
            for t in &l.tiles {
                let c = [(t.cover.l, t.cover.t), (t.cover.r, t.cover.b)]
                    .map(|(x, y)| (x * m.M11 + y * m.M21 + m.M31, x * m.M12 + y * m.M22 + m.M32));
                let (l, r) = (c[0].0.min(c[1].0), c[0].0.max(c[1].0));
                let (tp, b) = (c[0].1.min(c[1].1), c[0].1.max(c[1].1));
                if r < vis.l || l > vis.r || b < vis.t || tp > vis.b {
                    continue;
                }
                let s: IDXGISurface = t.tex.cast()?;
                let p = D2D1_BITMAP_PROPERTIES1 { pixelFormat: pf(), dpiX: 96., dpiY: 96., ..Default::default() };
                let bmp = self.dc.CreateBitmapFromDxgiSurface(&s, Some(&p))?;
                if !tiled {
                    self.dc.DrawBitmap(&bmp, None, 1., mode, None, None);
                    continue;
                }
                // a brush can sample past the tile edge into its border, so no seams show
                let br = self.dc.CreateBitmapBrush(
                    &bmp,
                    Some(&D2D1_BITMAP_BRUSH_PROPERTIES1 {
                        extendModeX: D2D1_EXTEND_MODE_CLAMP,
                        extendModeY: D2D1_EXTEND_MODE_CLAMP,
                        interpolationMode: if mode == D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC {
                            D2D1_INTERPOLATION_MODE_LINEAR
                        } else {
                            mode
                        },
                    }),
                    Some(&D2D1_BRUSH_PROPERTIES {
                        opacity: 1.,
                        transform: Matrix3x2::translation(t.hold.l, t.hold.t),
                    }),
                )?;
                self.dc.FillRectangle(&rect(t.cover), &br);
            }
            self.dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            self.dc.SetTransform(&Matrix3x2::identity());
            self.unclip();
            Ok(())
        }
    }
    /// Reads one pixel (raw coordinates) back from the GPU as straight RGBA.
    pub fn pixel(&self, im: &Image, x: f32, y: f32) -> Option<[u8; 4]> {
        let l = &im.levels[0];
        let (x, y) = (x * l.w as f32 / im.w as f32, y * l.h as f32 / im.h as f32);
        let t = l.tiles.iter().find(|t| t.cover.has(x, y))?;
        let (px, py) = ((x - t.hold.l) as u32, (y - t.hold.t) as u32);
        let b = D3D11_BOX { left: px, top: py, front: 0, right: px + 1, bottom: py + 1, back: 1 };
        unsafe {
            self.ctx.CopySubresourceRegion(&self.staging, 0, 0, 0, 0, &t.tex, 0, Some(&b));
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut m)).ok()?;
            let c = *(m.pData as *const [u8; 4]);
            self.ctx.Unmap(&self.staging, 0);
            let a = c[3].max(1) as u32;
            let u = |v: u8| ((v as u32 * 255 + a / 2) / a).min(255) as u8;
            Some([u(c[2]), u(c[1]), u(c[0]), c[3]])
        }
    }
}
fn pf() -> D2D1_PIXEL_FORMAT {
    D2D1_PIXEL_FORMAT { format: FMT, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }
}

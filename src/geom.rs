//! Orientation and view maths. Everything here is plain data so it can be unit tested.
use windows_numerics::Matrix3x2;

/// Mirror horizontally (if `flip`), then rotate clockwise by `rot` quarter turns.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Orient {
    pub rot: u8,
    pub flip: bool,
}

const EXIF: [(u8, bool); 8] =
    [(0, false), (0, true), (2, false), (2, true), (3, true), (1, false), (1, true), (3, false)];

impl Orient {
    pub fn from_exif(v: u16) -> Self {
        let (rot, flip) = EXIF[if (1..=8).contains(&v) { v as usize - 1 } else { 0 }];
        Self { rot, flip }
    }
    pub fn to_exif(self) -> u16 {
        EXIF.iter().position(|&e| e == (self.rot, self.flip)).unwrap() as u16 + 1
    }
    pub fn rotated(self, quarter_turns: u8) -> Self {
        Self { rot: (self.rot + quarter_turns) % 4, ..self }
    }
    pub fn mirrored(self) -> Self {
        Self { rot: (4 - self.rot) % 4, flip: !self.flip }
    }
    pub fn size(self, w: u32, h: u32) -> (u32, u32) {
        if self.rot % 2 == 1 { (h, w) } else { (w, h) }
    }
    /// Maps raw pixel coordinates to upright ones, for a raw image of w x h.
    pub fn matrix(self, w: f32, h: f32) -> Matrix3x2 {
        let m = |a, b, c, d, e, f| Matrix3x2 { M11: a, M12: b, M21: c, M22: d, M31: e, M32: f };
        let f = if self.flip { m(-1., 0., 0., 1., w, 0.) } else { m(1., 0., 0., 1., 0., 0.) };
        let r = match self.rot {
            0 => m(1., 0., 0., 1., 0., 0.),
            1 => m(0., 1., -1., 0., h, 0.),
            2 => m(-1., 0., 0., -1., w, h),
            _ => m(0., -1., 1., 0., 0., w),
        };
        f * r
    }
    /// Maps an upright point back to raw coordinates.
    pub fn to_raw(self, x: f32, y: f32, w: f32, h: f32) -> (f32, f32) {
        let (x, y) = match self.rot {
            0 => (x, y),
            1 => (y, h - x),
            2 => (w - x, h - y),
            _ => (w - y, x),
        };
        (if self.flip { w - x } else { x }, y)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct R {
    pub l: f32,
    pub t: f32,
    pub r: f32,
    pub b: f32,
}
impl R {
    pub fn new(l: f32, t: f32, r: f32, b: f32) -> Self {
        Self { l, t, r, b }
    }
    pub fn w(&self) -> f32 {
        self.r - self.l
    }
    pub fn h(&self) -> f32 {
        self.b - self.t
    }
    pub fn has(&self, x: f32, y: f32) -> bool {
        x >= self.l && x < self.r && y >= self.t && y < self.b
    }
    pub fn center(&self) -> (f32, f32) {
        ((self.l + self.r) / 2., (self.t + self.b) / 2.)
    }
    pub fn inset(&self, d: f32) -> Self {
        Self::new(self.l + d, self.t + d, self.r - d, self.b - d)
    }
}

pub const MAX_ZOOM: f32 = 64.0;

#[derive(Clone, Copy, Debug)]
pub struct View {
    pub scale: f32,
    pub target: f32,
    pub ox: f32,
    pub oy: f32,
    pub fit: bool,
    anchor: (f32, f32, f32, f32), // screen x,y / image x,y
}
impl Default for View {
    fn default() -> Self {
        Self { scale: 1., target: 1., ox: 0., oy: 0., fit: true, anchor: (0., 0., 0., 0.) }
    }
}
impl View {
    pub fn fit_scale(area: R, w: f32, h: f32) -> f32 {
        (area.w() / w).min(area.h() / h).min(1.0).max(0.0001)
    }
    pub fn moving(&self) -> bool {
        self.scale != self.target
    }
    pub fn zoom_to(&mut self, target: f32, sx: f32, sy: f32) {
        self.target = target;
        self.anchor = (sx, sy, (sx - self.ox) / self.scale, (sy - self.oy) / self.scale);
    }
    pub fn zoom_by(&mut self, f: f32, sx: f32, sy: f32, area: R, w: f32, h: f32) {
        let fit = Self::fit_scale(area, w, h);
        let mut t = (self.target * f).clamp(fit.min(0.05), MAX_ZOOM);
        // stop at 100% when passing it, so real pixels are easy to reach
        if (self.target < 0.999 && t > 1.0) || (self.target > 1.001 && t < 1.0) {
            t = 1.0;
        }
        self.fit = t <= fit * 1.001 && fit < 1.0;
        if self.fit {
            t = fit;
        }
        self.zoom_to(t, sx, sy);
    }
    pub fn set_fit(&mut self, area: R, w: f32, h: f32, animate: bool) {
        self.fit = true;
        let (cx, cy) = area.center();
        self.zoom_to(Self::fit_scale(area, w, h), cx, cy);
        if !animate {
            self.scale = self.target;
        }
        self.clamp(area, w, h);
    }
    pub fn step(&mut self, dt: f32, area: R, w: f32, h: f32) {
        if self.moving() {
            let k = 1.0 - (-dt * 20.0).exp();
            self.scale *= (self.target / self.scale).powf(k);
            if (self.target / self.scale).ln().abs() < 0.002 {
                self.scale = self.target;
            }
            let (sx, sy, ix, iy) = self.anchor;
            self.ox = sx - ix * self.scale;
            self.oy = sy - iy * self.scale;
        }
        self.clamp(area, w, h);
    }
    pub fn clamp(&mut self, area: R, w: f32, h: f32) {
        let ax = |o: f32, len: f32, lo: f32, hi: f32| {
            if len <= hi - lo { (lo + hi - len) / 2. } else { o.clamp(hi - len, lo) }
        };
        self.ox = ax(self.ox, w * self.scale, area.l, area.r);
        self.oy = ax(self.oy, h * self.scale, area.t, area.b);
        if !self.moving() {
            self.ox = self.ox.round();
            self.oy = self.oy.round();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exif_round_trip_and_raw_mapping() {
        for e in 1..=8 {
            let o = Orient::from_exif(e);
            assert_eq!(o.to_exif(), e);
            assert_eq!(o.mirrored().mirrored(), o);
            let m = o.matrix(30., 20.);
            let (x, y) = (7., 3.);
            let (u, v) = (x * m.M11 + y * m.M21 + m.M31, x * m.M12 + y * m.M22 + m.M32);
            assert_eq!(o.to_raw(u, v, 30., 20.), (x, y), "exif {e}");
        }
        // orientation 5 is a transpose
        let m = Orient::from_exif(5).matrix(30., 20.);
        assert_eq!((7. * m.M11 + 3. * m.M21 + m.M31, 7. * m.M12 + 3. * m.M22 + m.M32), (3., 7.));
    }
    #[test]
    fn mirror_is_applied_after_rotation() {
        let o = Orient::from_exif(6); // upright size 20x30
        let (a, b) = (o.matrix(30., 20.), o.mirrored().matrix(30., 20.));
        let ux = |m: &Matrix3x2| 7. * m.M11 + 3. * m.M21 + m.M31;
        assert_eq!(ux(&b), 20. - ux(&a));
    }
    #[test]
    fn zoom_keeps_point_under_cursor() {
        let area = R::new(0., 0., 1000., 800.);
        let mut v = View::default();
        v.set_fit(area, 4000., 3000., false);
        v.zoom_by(4.0, 300., 200., area, 4000., 3000.);
        let before = ((300. - v.ox) / v.scale, (200. - v.oy) / v.scale);
        for _ in 0..200 {
            v.step(0.016, area, 4000., 3000.);
        }
        assert!(!v.moving());
        assert!(((300. - v.ox) / v.scale - before.0).abs() < 2.0);
        assert!(((200. - v.oy) / v.scale - before.1).abs() < 2.0);
    }
}

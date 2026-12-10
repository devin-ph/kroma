//! OKLab / OKLCH colour spaces, WCAG contrast, Kozo paper warmth, and mineral pigment helpers.
//! Exact 1:1 port of the colour math from `palette-interpreter.py` (ADR-0001, ADR-0012, ADR-0013).

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const POLARITY_THRESHOLD: f64 = 0.54;
pub const MIN_CONTRAST: f64 = 4.5;
pub const MIN_SELECTION_CONTRAST: f64 = 3.0;
pub const MIN_ACCENT_DISTANCE: f64 = 0.08;
// Margins so guarantees survive 8-bit sRGB channel rounding.
pub const CONTRAST_TARGET: f64 = MIN_CONTRAST + 0.06;
pub const SELECTION_CONTRAST_TARGET: f64 = MIN_SELECTION_CONTRAST + 0.05;
pub const DISTANCE_TARGET: f64 = MIN_ACCENT_DISTANCE + 0.005;

// Quiet Botanical Kozo paper warmth & mineral pigment tempering (DESIGN.md §2.2).
pub const KOZO_ANCHOR_DARK: (f64, f64, f64) = (0.21, 0.010, 68.0);
pub const KOZO_ANCHOR_LIGHT: (f64, f64, f64) = (0.956, 0.011, 82.0);
pub const KOZO_BLEND: f64 = 0.22;
pub const PIGMENT_MAX_C: f64 = 0.135;
pub const BRIGHT_STEP: f64 = 0.07;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Polarity {
    Dark,
    Light,
}

impl Polarity {
    pub fn as_str(self) -> &'static str {
        match self {
            Polarity::Dark => "dark",
            Polarity::Light => "light",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(Polarity::Dark),
            "light" => Some(Polarity::Light),
            _ => None,
        }
    }

    pub fn background_l_bounds(self) -> (f64, f64) {
        match self {
            Polarity::Dark => (0.16, 0.24),
            Polarity::Light => (0.92, 0.98),
        }
    }

    pub fn kozo_anchor(self) -> (f64, f64, f64) {
        match self {
            Polarity::Dark => KOZO_ANCHOR_DARK,
            Polarity::Light => KOZO_ANCHOR_LIGHT,
        }
    }
}

impl std::fmt::Display for Polarity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Error)]
pub enum ColorError {
    #[error("not a #rrggbb colour: {0:?}")]
    InvalidHex(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub fn from_hex(value: &str) -> Result<Self, ColorError> {
        let s = value.trim().strip_prefix('#').unwrap_or(value.trim());
        if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ColorError::InvalidHex(value.to_string()));
        }
        let r = u8::from_str_radix(&s[0..2], 16).map_err(|_| ColorError::InvalidHex(value.to_string()))?;
        let g = u8::from_str_radix(&s[2..4], 16).map_err(|_| ColorError::InvalidHex(value.to_string()))?;
        let b = u8::from_str_radix(&s[4..6], 16).map_err(|_| ColorError::InvalidHex(value.to_string()))?;
        Ok(Rgb(r, g, b))
    }

    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.0, self.1, self.2)
    }

    pub fn from_f64(r: f64, g: f64, b: f64) -> Self {
        let clamp = |c: f64| c.round_ties_even().clamp(0.0, 255.0) as u8;
        Rgb(clamp(r), clamp(g), clamp(b))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OkLab {
    pub l: f64,
    pub a: f64,
    pub b: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OkLch {
    pub l: f64,
    pub c: f64,
    pub h: f64,
}

#[inline]
pub fn to_linear(c: u8) -> f64 {
    let c = f64::from(c) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
pub fn from_linear(c: f64) -> f64 {
    let s = if c <= 0.0031308 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    s * 255.0
}

#[inline]
pub fn lab_rgb(rgb: Rgb) -> OkLab {
    let r = to_linear(rgb.0);
    let g = to_linear(rgb.1);
    let b = to_linear(rgb.2);
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    OkLab {
        l: 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        a: 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        b: 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    }
}

#[inline]
pub fn lab_linear(l_in: f64, a: f64, b: f64) -> (f64, f64, f64) {
    let l = (l_in + 0.3963377774 * a + 0.2158037573 * b).powi(3);
    let m = (l_in - 0.1055613458 * a - 0.0638541728 * b).powi(3);
    let s = (l_in - 0.0894841775 * a - 1.2914855480 * b).powi(3);
    (
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    )
}

#[inline]
pub fn lch_lab(lab: OkLab) -> OkLch {
    OkLch {
        l: lab.l,
        c: lab.a.hypot(lab.b),
        h: lab.b.atan2(lab.a).to_degrees().rem_euclid(360.0),
    }
}

#[inline]
pub fn lch_rgb(rgb: Rgb) -> OkLch {
    lch_lab(lab_rgb(rgb))
}

/// Convert OKLCH `(l, c, h)` to in-gamut sRGB `Rgb`, binary-searching chroma downward at fixed L and h.
pub fn lch_to_rgb(l: f64, c: f64, h: f64) -> Rgb {
    let l = l.clamp(0.0, 1.0);
    let mut chroma = c.max(0.0);
    let rad = h.to_radians();
    let (sin_h, cos_h) = rad.sin_cos();

    let linear = |ch: f64| lab_linear(l, ch * cos_h, ch * sin_h);
    let inside = |(r, g, b): (f64, f64, f64)| {
        (-1e-6..=1.0 + 1e-6).contains(&r)
            && (-1e-6..=1.0 + 1e-6).contains(&g)
            && (-1e-6..=1.0 + 1e-6).contains(&b)
    };

    if !inside(linear(chroma)) {
        let (mut low, mut high) = (0.0, chroma);
        for _ in 0..30 {
            let middle = (low + high) / 2.0;
            if inside(linear(middle)) {
                low = middle;
            } else {
                high = middle;
            }
        }
        chroma = low;
    }

    let (r, g, b) = linear(chroma);
    Rgb::from_f64(
        from_linear(r.clamp(0.0, 1.0)),
        from_linear(g.clamp(0.0, 1.0)),
        from_linear(b.clamp(0.0, 1.0)),
    )
}

/// OKLab mix: `weight = 0.0` is all `a`, `1.0` is all `b`.
pub fn mix(a: Rgb, b: Rgb, weight: f64) -> Rgb {
    let la = lab_rgb(a);
    let lb = lab_rgb(b);
    let l = la.l + (lb.l - la.l) * weight;
    let ca = la.a + (lb.a - la.a) * weight;
    let cb = la.b + (lb.b - la.b) * weight;
    lch_to_rgb(l, ca.hypot(cb), cb.atan2(ca).to_degrees().rem_euclid(360.0))
}

#[inline]
pub fn lab_dist(a: OkLab, b: OkLab) -> f64 {
    let dl = a.l - b.l;
    let da = a.a - b.a;
    let db = a.b - b.b;
    (dl * dl + da * da + db * db).sqrt()
}

#[inline]
pub fn delta_e(a: Rgb, b: Rgb) -> f64 {
    lab_dist(lab_rgb(a), lab_rgb(b))
}

/// Signed shortest rotation from `h` to `toward`, in degrees `[-180, 180)`.
#[inline]
pub fn hue_offset(h: f64, toward: f64) -> f64 {
    (toward - h + 180.0).rem_euclid(360.0) - 180.0
}

#[inline]
pub fn luminance(rgb: Rgb) -> f64 {
    0.2126 * to_linear(rgb.0) + 0.7152 * to_linear(rgb.1) + 0.0722 * to_linear(rgb.2)
}

#[inline]
pub fn contrast(a: Rgb, b: Rgb) -> f64 {
    let la = luminance(a);
    let lb = luminance(b);
    let (high, low) = if la >= lb { (la, lb) } else { (lb, la) };
    (high + 0.05) / (low + 0.05)
}

/// Adjust OKLCH lightness (lifted in Dark, darkened in Light) until `value` reaches `target` contrast on all `grounds`.
pub fn solve_contrast(value: Rgb, grounds: &[Rgb], polarity: Polarity, target: f64) -> Rgb {
    if grounds.iter().all(|&g| contrast(value, g) >= target) {
        return value;
    }
    let OkLch { l, c, h } = lch_rgb(value);
    match polarity {
        Polarity::Dark => {
            let (mut low, mut high) = (l, 1.0);
            for _ in 0..30 {
                let middle = (low + high) / 2.0;
                let cand = lch_to_rgb(middle, c, h);
                if grounds.iter().all(|&g| contrast(cand, g) >= target) {
                    high = middle;
                } else {
                    low = middle;
                }
            }
            let found = lch_to_rgb(high, c, h);
            if grounds.iter().all(|&g| contrast(found, g) >= target) {
                return found;
            }
            let warm_white = Rgb(0xf5, 0xf4, 0xf0);
            if grounds.iter().all(|&g| contrast(warm_white, g) >= target) {
                warm_white
            } else {
                Rgb(0xff, 0xff, 0xff)
            }
        }
        Polarity::Light => {
            let (mut low, mut high) = (0.0, l);
            for _ in 0..30 {
                let middle = (low + high) / 2.0;
                let cand = lch_to_rgb(middle, c, h);
                if grounds.iter().all(|&g| contrast(cand, g) >= target) {
                    low = middle;
                } else {
                    high = middle;
                }
            }
            let found = lch_to_rgb(low, c, h);
            if grounds.iter().all(|&g| contrast(found, g) >= target) {
                return found;
            }
            let warm_black = Rgb(0x1a, 0x19, 0x17);
            if grounds.iter().all(|&g| contrast(warm_black, g) >= target) {
                warm_black
            } else {
                Rgb(0x00, 0x00, 0x00)
            }
        }
    }
}

/// Temper chroma to the mineral pigment ceiling and solve contrast on `grounds`.
pub fn temper_accent(l: f64, c: f64, h: f64, grounds: &[Rgb], polarity: Polarity, cap: f64) -> Rgb {
    let mut chroma = c.max(0.0).min(cap - 0.001);
    let mut colour = solve_contrast(lch_to_rgb(l, chroma, h), grounds, polarity, CONTRAST_TARGET);
    while lch_rgb(colour).c > cap && chroma > 0.002 {
        chroma = (chroma - 0.002).max(0.0);
        colour = solve_contrast(lch_to_rgb(l, chroma, h), grounds, polarity, CONTRAST_TARGET);
    }
    colour
}

/// Text colour for content drawn on `ground` (guaranteed >= 4.56:1 on any colour).
pub fn ink_on(ground: Rgb) -> Rgb {
    let OkLch { c, h, .. } = lch_rgb(ground);
    let black = Rgb(0x00, 0x00, 0x00);
    let white = Rgb(0xff, 0xff, 0xff);
    let dark = [
        lch_to_rgb(0.20, c.min(0.025), h),
        lch_to_rgb(0.14, c.min(0.025), h),
        lch_to_rgb(0.08, c.min(0.025), h),
        black,
    ];
    let light = [
        lch_to_rgb(0.96, c.min(0.015), h),
        lch_to_rgb(0.98, c.min(0.015), h),
        white,
    ];
    let prefer_dark = contrast(black, ground) >= contrast(white, ground);
    let order: Vec<Rgb> = if prefer_dark {
        dark.into_iter().chain(light).collect()
    } else {
        light.into_iter().chain(dark).collect()
    };
    for candidate in order {
        if contrast(candidate, ground) >= CONTRAST_TARGET {
            return candidate;
        }
    }
    if prefer_dark { black } else { white }
}

/// Shift `value` toward higher contrast: lighter in Dark (<= 0.94), darker in Light (>= 0.22).
pub fn emphasise(value: Rgb, grounds: &[Rgb], polarity: Polarity, cap: Option<f64>) -> Rgb {
    let OkLch { l, c, h } = lch_rgb(value);
    let next_l = match polarity {
        Polarity::Dark => (l + BRIGHT_STEP).min(0.94),
        Polarity::Light => (l - BRIGHT_STEP).max(0.22),
    };
    if let Some(cap) = cap {
        temper_accent(next_l, c.min(cap), h, grounds, polarity, cap)
    } else {
        solve_contrast(lch_to_rgb(next_l, c, h), grounds, polarity, CONTRAST_TARGET)
    }
}

/// Blend a ground ~22% in OKLab toward the unbleached Kozo paper natural-fibre anchor.
pub fn warm_ground(value: Rgb, polarity: Polarity) -> Rgb {
    let (al, ac, ah) = polarity.kozo_anchor();
    mix(value, lch_to_rgb(al, ac, ah), KOZO_BLEND)
}

/// Exact port of Python's `colorsys.rgb_to_hls` returning `(h, l, s)` each in `[0.0, 1.0]`.
pub fn rgb_to_hls(rgb: Rgb) -> (f64, f64, f64) {
    let r = f64::from(rgb.0) / 255.0;
    let g = f64::from(rgb.1) / 255.0;
    let b = f64::from(rgb.2) / 255.0;
    let maxc = r.max(g).max(b);
    let minc = r.min(g).min(b);
    let sumc = maxc + minc;
    let rangec = maxc - minc;
    let l = sumc / 2.0;
    if (minc - maxc).abs() < f64::EPSILON {
        return (0.0, l, 0.0);
    }
    let s = if l <= 0.5 {
        rangec / sumc
    } else {
        rangec / (2.0 - maxc - minc)
    };
    let rc = (maxc - r) / rangec;
    let gc = (maxc - g) / rangec;
    let bc = (maxc - b) / rangec;
    let mut h = if (r - maxc).abs() < f64::EPSILON {
        bc - gc
    } else if (g - maxc).abs() < f64::EPSILON {
        2.0 + rc - bc
    } else {
        4.0 + gc - rc
    };
    h = (h / 6.0).rem_euclid(1.0);
    (h, l, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let c = Rgb::from_hex("#1e1f24").unwrap();
        assert_eq!(c, Rgb(0x1e, 0x1f, 0x24));
        assert_eq!(c.to_hex(), "#1e1f24");
        assert!(Rgb::from_hex("#zzz").is_err());
    }

    #[test]
    fn oklab_roundtrip_primary_and_midtones() {
        for rgb in [
            Rgb(0, 0, 0),
            Rgb(255, 255, 255),
            Rgb(180, 72, 54),
            Rgb(42, 128, 170),
            Rgb(240, 236, 228),
        ] {
            let lch = lch_rgb(rgb);
            let back = lch_to_rgb(lch.l, lch.c, lch.h);
            assert!(
                (rgb.0 as i16 - back.0 as i16).abs() <= 1
                    && (rgb.1 as i16 - back.1 as i16).abs() <= 1
                    && (rgb.2 as i16 - back.2 as i16).abs() <= 1,
                "roundtrip drift for {rgb:?} -> {back:?}"
            );
        }
    }

    #[test]
    fn contrast_solver_guarantees_wcag() {
        let dark_bg = Rgb::from_hex("#181715").unwrap();
        let light_bg = Rgb::from_hex("#f4f2ec").unwrap();
        let accent_dark = temper_accent(0.50, 0.18, 220.0, &[dark_bg], Polarity::Dark, PIGMENT_MAX_C);
        assert!(contrast(accent_dark, dark_bg) >= MIN_CONTRAST);
        assert!(lch_rgb(accent_dark).c <= PIGMENT_MAX_C + 0.0005);

        let accent_light = temper_accent(0.70, 0.18, 220.0, &[light_bg], Polarity::Light, PIGMENT_MAX_C);
        assert!(contrast(accent_light, light_bg) >= MIN_CONTRAST);
        assert!(lch_rgb(accent_light).c <= PIGMENT_MAX_C + 0.0005);

        assert!(contrast(ink_on(accent_dark), accent_dark) >= MIN_CONTRAST);
        assert!(contrast(ink_on(accent_light), accent_light) >= MIN_CONTRAST);
    }

    #[test]
    fn hue_offset_wraps_shortest_path() {
        assert!((hue_offset(350.0, 10.0) - 20.0).abs() < 1e-9);
        assert!((hue_offset(10.0, 350.0) + 20.0).abs() < 1e-9);
    }
}

//! OKLCH hue-family wallpaper interpreter (ADR-0001, ADR-0012, ADR-0013).
//!
//! Reads a wallpaper cropped to 16:9 cover (as `awww` displays it), derives perceptual polarity,
//! ranks hue families by `area * min(1, C / 0.16)`, synthesises a bidirectional semantic palette
//! with Kozo warmth and mineral pigment tempering, and verifies every contrast & chroma invariant.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use anyhow::{Context, Result, bail};
use fast_image_resize::images::{Image as FirImage, ImageRef as FirImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::{DynamicImage, ImageDecoder, ImageReader, RgbImage};
use serde::{Deserialize, Serialize};

use crate::color::{
    CONTRAST_TARGET, DISTANCE_TARGET, MIN_ACCENT_DISTANCE, MIN_CONTRAST, MIN_SELECTION_CONTRAST,
    PIGMENT_MAX_C, POLARITY_THRESHOLD, Polarity, Rgb, SELECTION_CONTRAST_TARGET, contrast, delta_e,
    emphasise, hue_offset, ink_on, lab_dist, lab_rgb, lch_lab, lch_rgb, lch_to_rgb, mix,
    rgb_to_hls, solve_contrast, temper_accent, warm_ground,
};

pub const CHROMATIC_C: f64 = 0.03;
pub const STATUS_ANCHORS: [(&str, f64); 4] = [
    ("error", 25.0),
    ("warning", 80.0),
    ("success", 145.0),
    ("info", 235.0),
];
pub const STATUS_WINDOW: f64 = 20.0;
pub const STATUS_PULL: f64 = 12.0;
pub const STATUS_MIN_C: f64 = 0.10;
pub const STATUS_MAX_C: f64 = 0.17;
pub const STATUS_TAKEN: f64 = 8.0;
pub const EXTRACTED: usize = 6;

pub const SAMPLE_W: u32 = 320;
pub const SAMPLE_H: u32 = 180;
pub const FAMILY_MIN_C: f64 = 0.04;
pub const TINT_MIN_C: f64 = 0.015;
pub const FAMILY_SPAN: f64 = 25.0;
pub const FAMILY_MIN_SHARE: f64 = 0.005;
pub const FAMILY_C_QUANTILE: f64 = 0.75;
pub const FAMILY_MAX_C: f64 = 0.20;
pub const FULL_C: f64 = 0.16;
pub const SEED_MIN_SHARE: f64 = 0.02;
pub const SEED_DETAIL_C: f64 = 0.05;
pub const ANALOGOUS: f64 = 30.0;

pub const ON_PAIRS: [(&str, &str); 7] = [
    ("on_accent", "accent"),
    ("on_accent_alt", "accent_alt"),
    ("on_selection", "selection"),
    ("on_error", "error"),
    ("on_warning", "warning"),
    ("on_success", "success"),
    ("on_info", "info"),
];

pub const DARK_ROLES: [&str; 31] = [
    "background",
    "background_alt",
    "surface",
    "surface_alt",
    "foreground",
    "foreground_bright",
    "foreground_muted",
    "accent",
    "accent_alt",
    "accent_bright",
    "accent_alt_bright",
    "selection",
    "border",
    "border_active",
    "border_active_bright",
    "shadow",
    "on_accent",
    "on_accent_alt",
    "on_selection",
    "error",
    "error_bright",
    "warning",
    "warning_bright",
    "success",
    "success_bright",
    "info",
    "info_bright",
    "on_error",
    "on_warning",
    "on_success",
    "on_info",
];

pub const ORDER: [&str; 53] = [
    "background",
    "background_alt",
    "surface",
    "surface_alt",
    "foreground",
    "foreground_muted",
    "foreground_bright",
    "accent",
    "accent_bright",
    "accent_alt",
    "accent_alt_bright",
    "border",
    "border_active",
    "border_active_bright",
    "selection",
    "success",
    "success_bright",
    "warning",
    "warning_bright",
    "error",
    "error_bright",
    "info",
    "info_bright",
    "on_accent",
    "on_accent_alt",
    "on_selection",
    "on_error",
    "on_warning",
    "on_success",
    "on_info",
    "shadow",
    "extracted_1",
    "extracted_2",
    "extracted_3",
    "extracted_4",
    "extracted_5",
    "extracted_6",
    "color0",
    "color1",
    "color2",
    "color3",
    "color4",
    "color5",
    "color6",
    "color7",
    "color8",
    "color9",
    "color10",
    "color11",
    "color12",
    "color13",
    "color14",
    "color15",
];

/// Sampled quantised pixel bucket `(share, L, C, h)`.
#[derive(Debug, Clone, Copy)]
pub struct SamplePixel {
    pub share: f64,
    pub l: f64,
    pub c: f64,
    pub h: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HueFamily {
    pub share: f64,
    pub l: f64,
    pub c: f64,
    pub h: f64,
    pub rank: f64,
}

#[derive(Debug, Clone)]
pub struct WallpaperAnalysis {
    pub mean_l: f64,
    pub med_l: f64,
    pub brightness: f64,
    pub polarity: Polarity,
    pub families: Vec<HueFamily>,
}

#[derive(Debug, Clone)]
pub struct PaletteNotes {
    pub polarity: Polarity,
    pub brightness: f64,
    pub mean_l: f64,
    pub med_l: f64,
    pub swatches: Vec<String>,
    pub families_count: usize,
    pub seed: (f64, f64, f64),
    pub status_source: BTreeMap<String, &'static str>,
}

#[derive(Debug, Clone)]
pub struct PaletteOutput {
    pub roles: BTreeMap<String, Rgb>,
    pub dark_roles: BTreeMap<String, Rgb>,
    pub notes: PaletteNotes,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThumbnailMeta {
    pub polarity: Polarity,
    pub brightness: f64,
    pub swatches: Vec<String>,
}

/// Open an image, apply EXIF orientation, and convert to RGB8.
pub fn open_rgb_oriented(path: &Path) -> Result<RgbImage> {
    let reader = ImageReader::open(path)
        .with_context(|| format!("cannot open {}", path.display()))?
        .with_guessed_format()
        .with_context(|| format!("cannot detect format of {}", path.display()))?;
    let mut decoder = reader
        .into_decoder()
        .with_context(|| format!("cannot decode {}", path.display()))?;
    let orientation = decoder.orientation().ok();
    let mut dynamic = DynamicImage::from_decoder(decoder)
        .with_context(|| format!("cannot decode image data in {}", path.display()))?;
    if let Some(orient) = orientation {
        dynamic.apply_orientation(orient);
    }
    Ok(dynamic.to_rgb8())
}

/// Center-crop to cover `(dst_w, dst_h)` aspect ratio and resize with Lanczos3 SIMD resizer.
pub fn cover_resize_rgb(img: &RgbImage, dst_w: u32, dst_h: u32) -> Result<RgbImage> {
    let (src_w, src_h) = img.dimensions();
    if src_w == 0 || src_h == 0 {
        bail!("empty image dimensions");
    }
    if src_w == dst_w && src_h == dst_h {
        return Ok(img.clone());
    }

    let scale = (f64::from(dst_w) / f64::from(src_w)).max(f64::from(dst_h) / f64::from(src_h));
    let crop_w = (f64::from(dst_w) / scale).min(f64::from(src_w));
    let crop_h = (f64::from(dst_h) / scale).min(f64::from(src_h));
    let left = ((f64::from(src_w) - crop_w) / 2.0).max(0.0);
    let top = ((f64::from(src_h) - crop_h) / 2.0).max(0.0);

    let src = FirImageRef::new(src_w, src_h, img.as_raw(), PixelType::U8x3)
        .context("failed to wrap source image")?;
    let mut dst = FirImage::new(dst_w, dst_h, PixelType::U8x3);
    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
        .crop(left, top, crop_w, crop_h);
    let mut resizer = Resizer::new();
    resizer
        .resize(&src, &mut dst, Some(&options))
        .context("failed to resize image")?;

    RgbImage::from_raw(dst_w, dst_h, dst.into_vec())
        .context("failed to build resized RGB image")
}

/// Extract quantised 6-bit OKLCH buckets from an RGB image (cropped to 320x180 if needed).
pub fn pixels_from_rgb(img: &RgbImage) -> Result<Vec<SamplePixel>> {
    let fitted = if img.dimensions() == (SAMPLE_W, SAMPLE_H) {
        std::borrow::Cow::Borrowed(img)
    } else {
        std::borrow::Cow::Owned(cover_resize_rgb(img, SAMPLE_W, SAMPLE_H)?)
    };

    let mut counts: HashMap<(u8, u8, u8), u32> = HashMap::with_capacity(4096);
    for px in fitted.pixels() {
        let key = (px[0] & 0xFC, px[1] & 0xFC, px[2] & 0xFC);
        *counts.entry(key).or_insert(0) += 1;
    }

    let total = f64::from(SAMPLE_W * SAMPLE_H);
    let mut result = Vec::with_capacity(counts.len());
    for ((r, g, b), n) in counts {
        let lch = lch_lab(lab_rgb(Rgb(r.saturating_add(2), g.saturating_add(2), b.saturating_add(2))));
        result.push(SamplePixel {
            share: f64::from(n) / total,
            l: lch.l,
            c: lch.c,
            h: lch.h,
        });
    }
    Ok(result)
}

pub fn pixels_from_path(path: &Path) -> Result<Vec<SamplePixel>> {
    let img = open_rgb_oriented(path)?;
    pixels_from_rgb(&img)
}

fn circular_mean(pairs: &[(f64, f64)]) -> f64 {
    let mut x = 0.0;
    let mut y = 0.0;
    for &(w, h) in pairs {
        let rad = h.to_radians();
        x += w * rad.cos();
        y += w * rad.sin();
    }
    y.atan2(x).to_degrees().rem_euclid(360.0)
}

fn weighted_quantile(mut pairs: Vec<(f64, f64)>, q: f64) -> f64 {
    pairs.sort_by(|a, b| a.1.total_cmp(&b.1));
    let total: f64 = pairs.iter().map(|(w, _)| *w).sum();
    let mut run = 0.0;
    for &(w, val) in &pairs {
        run += w;
        if run >= q * total {
            return val;
        }
    }
    pairs.last().map(|p| p.1).unwrap_or(0.0)
}

/// Group pixels with `C >= min_c` into hue families within `FAMILY_SPAN`, recentred & merged 3 times.
pub fn families(px: &[SamplePixel], min_c: f64) -> Vec<HueFamily> {
    let mut chromatic: Vec<SamplePixel> = px.iter().copied().filter(|p| p.c >= min_c).collect();
    chromatic.sort_by(|a, b| {
        b.share
            .total_cmp(&a.share)
            .then_with(|| a.h.total_cmp(&b.h))
            .then_with(|| a.l.total_cmp(&b.l))
    });

    struct Group {
        h: f64,
        px: Vec<SamplePixel>,
    }

    let mut groups: Vec<Group> = Vec::new();
    for p in chromatic {
        if let Some(group) = groups.iter_mut().find(|g| hue_offset(p.h, g.h).abs() <= FAMILY_SPAN) {
            group.px.push(p);
        } else {
            groups.push(Group { h: p.h, px: vec![p] });
        }
    }

    for _ in 0..3 {
        for group in &mut groups {
            let pairs: Vec<(f64, f64)> = group.px.iter().map(|p| (p.share * p.c, p.h)).collect();
            group.h = circular_mean(&pairs);
        }
        groups.sort_by(|a, b| {
            let sa: f64 = a.px.iter().map(|p| p.share).sum();
            let sb: f64 = b.px.iter().map(|p| p.share).sum();
            sb.total_cmp(&sa)
        });
        let mut merged: Vec<Group> = Vec::new();
        for group in groups {
            if let Some(other) = merged.iter_mut().find(|o| hue_offset(group.h, o.h).abs() <= FAMILY_SPAN) {
                other.px.extend(group.px);
            } else {
                merged.push(group);
            }
        }
        groups = merged;
    }

    let mut found = Vec::new();
    for group in groups {
        let share: f64 = group.px.iter().map(|p| p.share).sum();
        if share < FAMILY_MIN_SHARE {
            continue;
        }
        let c_pairs: Vec<(f64, f64)> = group.px.iter().map(|p| (p.share, p.c)).collect();
        let c = weighted_quantile(c_pairs, FAMILY_C_QUANTILE).min(FAMILY_MAX_C);
        let vivid: Vec<SamplePixel> = group.px.iter().copied().filter(|p| p.c >= c * 0.8).collect();
        let l_src = if vivid.is_empty() { &group.px } else { &vivid };
        let l_sum: f64 = l_src.iter().map(|p| p.share * p.l).sum();
        let w_sum: f64 = l_src.iter().map(|p| p.share).sum();
        let l = l_sum / w_sum;
        let h_pairs: Vec<(f64, f64)> = group.px.iter().map(|p| (p.share * p.c, p.h)).collect();
        let h = circular_mean(&h_pairs);
        let rank = share * (c / FULL_C).min(1.0);
        found.push(HueFamily { share, l, c, h, rank });
    }
    found.sort_by(|a, b| b.rank.total_cmp(&a.rank));
    found
}

pub fn analyse_pixels(px: &[SamplePixel]) -> WallpaperAnalysis {
    let mean_l: f64 = px.iter().map(|p| p.share * p.l).sum();
    let med_l = weighted_quantile(px.iter().map(|p| (p.share, p.l)).collect(), 0.5);
    let brightness = 0.5 * mean_l + 0.5 * med_l;
    let polarity = if brightness >= POLARITY_THRESHOLD {
        Polarity::Light
    } else {
        Polarity::Dark
    };
    let mut fams = families(px, FAMILY_MIN_C);
    if fams.is_empty() {
        fams = families(px, TINT_MIN_C);
    }
    WallpaperAnalysis {
        mean_l,
        med_l,
        brightness,
        polarity,
        families: fams,
    }
}

pub fn analyse_wallpaper(path: &Path) -> Result<WallpaperAnalysis> {
    let px = pixels_from_path(path)?;
    Ok(analyse_pixels(&px))
}

pub fn extract_swatches(fams: &[HueFamily], roles: &BTreeMap<String, Rgb>, polarity: Polarity) -> Vec<String> {
    let mut drops: Vec<String> = Vec::new();
    for fam in fams.iter().take(5) {
        let l = match polarity {
            Polarity::Dark => fam.l.max(0.60),
            Polarity::Light => fam.l.clamp(0.42, 0.62),
        };
        let c = fam.c.clamp(0.05, PIGMENT_MAX_C);
        let swatch = lch_to_rgb(l, c, fam.h).to_hex();
        if !drops.contains(&swatch) {
            drops.push(swatch);
        }
    }
    for key in ["accent", "accent_alt", "selection", "border_active", "foreground_muted"] {
        if drops.len() >= 4 {
            break;
        }
        if let Some(rgb) = roles.get(key) {
            let hex = rgb.to_hex();
            if !drops.contains(&hex) {
                drops.push(hex);
            }
        }
    }
    drops.truncate(5);
    drops
}

pub fn thumbnail_metadata(img: &RgbImage) -> Result<ThumbnailMeta> {
    let px = pixels_from_rgb(img)?;
    let analysis = analyse_pixels(&px);
    let ramp = build_ramp(&analysis.families, analysis.polarity)?;
    let swatches = extract_swatches(&analysis.families, &ramp.roles, analysis.polarity);
    Ok(ThumbnailMeta {
        polarity: analysis.polarity,
        brightness: (analysis.brightness * 10_000.0).round_ties_even() / 10_000.0,
        swatches,
    })
}

fn status_colour(
    preferred: (f64, f64, f64),
    anchor: f64,
    accent: Rgb,
    grounds: &[Rgb],
    polarity: Polarity,
) -> Result<Rgb> {
    let (l, c, h) = preferred;
    let acceptable = |colour: Rgb, min_chroma: f64| {
        let lch = lch_rgb(colour);
        grounds.iter().all(|&g| contrast(colour, g) >= CONTRAST_TARGET)
            && delta_e(colour, accent) >= DISTANCE_TARGET
            && lch.c >= min_chroma
            && hue_offset(lch.h, anchor).abs() <= STATUS_WINDOW - 1.0
    };

    let first = solve_contrast(lch_to_rgb(l, c, h), grounds, polarity, CONTRAST_TARGET);
    if acceptable(first, 0.085) {
        return Ok(first);
    }

    let target = lab_rgb(first);
    let l_values: Vec<f64> = match polarity {
        Polarity::Dark => (0..41).map(|step| 0.55 + f64::from(step) * 0.01).collect(),
        Polarity::Light => (0..29).map(|step| 0.32 + f64::from(step) * 0.01).collect(),
    };
    let dh_start = -(STATUS_WINDOW as i32) + 2;
    let dh_end = (STATUS_WINDOW as i32) - 1;

    for min_chroma in [0.085, 0.08] {
        let mut best: Option<Rgb> = None;
        let mut best_distance = f64::INFINITY;
        let mut dh = dh_start;
        while dh < dh_end {
            for &sl in &l_values {
                for chroma in [c, 0.10, 0.13, 0.16] {
                    let colour = lch_to_rgb(sl, chroma, (anchor + f64::from(dh)).rem_euclid(360.0));
                    let dist = lab_dist(lab_rgb(colour), target);
                    if dist < best_distance && acceptable(colour, min_chroma) {
                        best = Some(colour);
                        best_distance = dist;
                    }
                }
            }
            dh += 2;
        }
        if let Some(found) = best {
            return Ok(found);
        }
    }
    bail!("no {polarity} status colour near {anchor}° fits the guarantees")
}

pub struct RampResult {
    pub roles: BTreeMap<String, Rgb>,
    pub seed: (f64, f64, f64),
    pub status_source: BTreeMap<String, &'static str>,
}

pub fn build_ramp(fams: &[HueFamily], polarity: Polarity) -> Result<RampResult> {
    let mut roles: BTreeMap<String, Rgb> = BTreeMap::new();
    let mut status_source: BTreeMap<String, &'static str> = BTreeMap::new();

    let seed = if let Some(first) = fams.first() {
        let mut s = first.clone();
        if s.share < SEED_MIN_SHARE {
            s.c = s.c.min(SEED_DETAIL_C);
        }
        s
    } else {
        match polarity {
            Polarity::Light => HueFamily { share: 0.0, l: 0.50, c: 0.0, h: 85.0, rank: 0.0 },
            Polarity::Dark => HueFamily { share: 0.0, l: 0.70, c: 0.0, h: 250.0, rank: 0.0 },
        }
    };
    let (sl, sc, sh) = (seed.l, seed.c, seed.h);
    let others: Vec<&HueFamily> = fams.iter().skip(1).filter(|f| f.c >= FAMILY_MIN_C).collect();

    // Grounds, shadow and border with Kozo paper warmth.
    let paper_h;
    match polarity {
        Polarity::Dark => {
            paper_h = sh;
            let c0 = (sc / 3.0).min(0.015);
            roles.insert("background".into(), warm_ground(lch_to_rgb(0.19, c0, paper_h), Polarity::Dark));
            roles.insert("background_alt".into(), warm_ground(lch_to_rgb(0.22, c0, paper_h), Polarity::Dark));
            roles.insert("surface".into(), warm_ground(lch_to_rgb(0.255, c0, paper_h), Polarity::Dark));
            roles.insert("surface_alt".into(), warm_ground(lch_to_rgb(0.29, c0, paper_h), Polarity::Dark));
            roles.insert(
                "shadow".into(),
                lch_to_rgb(0.05, c0.min(0.015), (paper_h + hue_offset(paper_h, 68.0) * 0.25).rem_euclid(360.0)),
            );
            roles.insert("border".into(), lch_to_rgb(0.40, c0.max(sc * 0.22).min(0.035), paper_h));
        }
        Polarity::Light => {
            let achromatic = sc < 0.015;
            paper_h = if achromatic { 85.0 } else { sh };
            let c0 = if achromatic { 0.005 } else { (sc / 3.5).min(0.014) };
            roles.insert("background".into(), warm_ground(lch_to_rgb(0.955, c0, paper_h), Polarity::Light));
            roles.insert("background_alt".into(), warm_ground(lch_to_rgb(0.925, (c0 * 1.1).min(0.014), paper_h), Polarity::Light));
            roles.insert("surface".into(), warm_ground(lch_to_rgb(0.975, c0 * 0.75, paper_h), Polarity::Light));
            roles.insert("surface_alt".into(), warm_ground(lch_to_rgb(0.905, (c0 * 1.15).min(0.014), paper_h), Polarity::Light));
            roles.insert(
                "shadow".into(),
                lch_to_rgb(
                    0.28,
                    (c0 * 1.4).clamp(0.010, 0.025),
                    (paper_h + hue_offset(paper_h, 76.0) * 0.35).rem_euclid(360.0),
                ),
            );
            roles.insert("border".into(), lch_to_rgb(0.76, c0.max(sc * 0.22).min(0.030), paper_h));
        }
    }

    let bg = roles["background"];
    let every_ground = [bg, roles["background_alt"], roles["surface"], roles["surface_alt"]];
    let ink_grounds = [bg, roles["background_alt"]];

    // Foreground ink hierarchy.
    match polarity {
        Polarity::Dark => {
            let fg = solve_contrast(lch_to_rgb(0.92, (sc * 0.1).min(0.012), paper_h), &every_ground, Polarity::Dark, CONTRAST_TARGET);
            let fgb = solve_contrast(lch_to_rgb(0.965, (sc * 0.08).min(0.010), paper_h), &every_ground, Polarity::Dark, CONTRAST_TARGET);
            let fgm = solve_contrast(mix(fg, bg, 0.36), &every_ground, Polarity::Dark, CONTRAST_TARGET);
            roles.insert("foreground".into(), fg);
            roles.insert("foreground_bright".into(), fgb);
            roles.insert("foreground_muted".into(), fgm);
        }
        Polarity::Light => {
            let fg = solve_contrast(lch_to_rgb(0.23, (sc * 0.14).min(0.016), paper_h), &every_ground, Polarity::Light, CONTRAST_TARGET);
            let fgb = solve_contrast(lch_to_rgb(0.15, (sc * 0.12).min(0.014), paper_h), &every_ground, Polarity::Light, CONTRAST_TARGET);
            let fgm = solve_contrast(mix(fg, bg, 0.40), &every_ground, Polarity::Light, CONTRAST_TARGET);
            roles.insert("foreground".into(), fg);
            roles.insert("foreground_bright".into(), fgb);
            roles.insert("foreground_muted".into(), fgm);
        }
    }

    // Accents with mineral pigment tempering.
    let accent_h = if polarity == Polarity::Light && sc < 0.015 { paper_h } else { sh };
    let seed_accent_c = if sc < 0.02 {
        if polarity == Polarity::Light { 0.042 } else { 0.038 }
    } else {
        sc
    }
    .min(PIGMENT_MAX_C);
    let seed_target_l = match polarity {
        Polarity::Dark => sl.clamp(0.68, 0.85),
        Polarity::Light => sl.clamp(0.34, 0.49),
    };
    let accent = temper_accent(seed_target_l, seed_accent_c, accent_h, &ink_grounds, polarity, PIGMENT_MAX_C);
    roles.insert("accent".into(), accent);
    let accent_lch = lch_rgb(accent);
    let (al, ac, ah) = (accent_lch.l, accent_lch.c, accent_lch.h);

    let second_idx = others.iter().position(|f| hue_offset(f.h, sh).abs() >= FAMILY_SPAN);
    let second = second_idx.map(|i| others[i]);
    let accent_alt = if let Some(sec) = second {
        let s2l = match polarity {
            Polarity::Dark => sec.l.clamp(0.68, 0.85),
            Polarity::Light => sec.l.clamp(0.34, 0.49),
        };
        temper_accent(s2l, sec.c, sec.h, &ink_grounds, polarity, PIGMENT_MAX_C)
    } else {
        let toward = others.first().map(|f| f.h).unwrap_or(ah + ANALOGOUS);
        let turn = if hue_offset(ah, toward) >= 0.0 { ANALOGOUS } else { -ANALOGOUS };
        let alt_l = match polarity {
            Polarity::Dark => (al + 0.05).min(0.84),
            Polarity::Light => (al - 0.05).max(0.34),
        };
        temper_accent(
            alt_l,
            (seed_accent_c * 0.8).max(0.04),
            (ah + turn).rem_euclid(360.0),
            &ink_grounds,
            polarity,
            PIGMENT_MAX_C,
        )
    };
    roles.insert("accent_alt".into(), accent_alt);

    let rest: Vec<&HueFamily> = others
        .iter()
        .enumerate()
        .filter(|&(i, _)| Some(i) != second_idx)
        .map(|(_, &f)| f)
        .collect();

    let border_active = if let Some(first_rest) = rest.first() {
        let bl = match polarity {
            Polarity::Dark => first_rest.l.clamp(0.65, 0.85),
            Polarity::Light => first_rest.l.clamp(0.34, 0.52),
        };
        temper_accent(bl, first_rest.c, first_rest.h, &ink_grounds, polarity, PIGMENT_MAX_C)
    } else {
        let bl = match polarity {
            Polarity::Dark => al - 0.05,
            Polarity::Light => al + 0.06,
        };
        temper_accent(bl, ac * 0.85, ah, &ink_grounds, polarity, PIGMENT_MAX_C)
    };
    roles.insert("border_active".into(), border_active);

    let sel_l = match polarity {
        Polarity::Dark => 0.66,
        Polarity::Light => 0.56,
    };
    let sel_raw = if rest.len() > 1 {
        lch_to_rgb(sel_l, rest[1].c.min(PIGMENT_MAX_C), rest[1].h)
    } else {
        lch_to_rgb(sel_l, (seed_accent_c * 0.65).max(0.045), ah)
    };
    roles.insert("selection".into(), solve_contrast(sel_raw, &[bg], polarity, SELECTION_CONTRAST_TARGET));

    for name in ["accent", "accent_alt", "border_active"] {
        let bright = emphasise(roles[name], &ink_grounds, polarity, Some(PIGMENT_MAX_C));
        roles.insert(format!("{name}_bright"), bright);
    }

    // Extracted top hue families.
    let pool: Vec<&HueFamily> = fams.iter().filter(|f| f.c >= FAMILY_MIN_C).take(EXTRACTED).collect();
    let extracted: Vec<Rgb> = if !pool.is_empty() {
        pool.iter()
            .map(|f| {
                let el = match polarity {
                    Polarity::Dark => f.l.clamp(0.66, 0.86),
                    Polarity::Light => f.l.clamp(0.32, 0.50),
                };
                temper_accent(el, f.c, f.h, &ink_grounds, polarity, PIGMENT_MAX_C)
            })
            .collect()
    } else {
        let base_l = match polarity {
            Polarity::Dark => 0.76,
            Polarity::Light => 0.45,
        };
        let mut v: Vec<Rgb> = [0.0, 40.0, -40.0, 20.0, -20.0]
            .into_iter()
            .map(|d| {
                temper_accent(
                    base_l,
                    (seed_accent_c * 0.8).max(0.035),
                    (ah + d).rem_euclid(360.0),
                    &ink_grounds,
                    polarity,
                    PIGMENT_MAX_C,
                )
            })
            .collect();
        v.push(roles["accent_alt"]);
        v
    };
    for idx in 0..EXTRACTED {
        roles.insert(format!("extracted_{}", idx + 1), extracted[idx % extracted.len()]);
    }

    // Status roles.
    let mut taken = vec![sh];
    if let Some(sec) = second {
        taken.push(sec.h);
    }
    if let Some(r0) = rest.first() {
        taken.push(r0.h);
    }
    let (status_l, c_lo, c_hi) = match polarity {
        Polarity::Dark => (0.73, 0.11, 0.14),
        Polarity::Light => (0.48, 0.10, 0.15),
    };
    for (name, anchor) in STATUS_ANCHORS {
        let near = fams
            .iter()
            .filter(|f| {
                f.c >= STATUS_MIN_C
                    && taken.iter().all(|&t| hue_offset(f.h, t).abs() > STATUS_TAKEN)
                    && hue_offset(f.h, anchor).abs() <= STATUS_WINDOW
            })
            .max_by(|a, b| a.share.total_cmp(&b.share));

        let preferred = if let Some(pick) = near {
            let pl = match polarity {
                Polarity::Dark => pick.l.max(0.70),
                Polarity::Light => pick.l.min(0.50),
            };
            status_source.insert(name.into(), "family");
            (pl, pick.c.min(STATUS_MAX_C), pick.h)
        } else {
            let pull = if sc >= CHROMATIC_C {
                hue_offset(anchor, sh).clamp(-STATUS_PULL, STATUS_PULL)
            } else {
                0.0
            };
            let base_c = if sc > 0.0 { sc } else { 0.12 };
            status_source.insert(name.into(), "synth");
            (status_l, base_c.clamp(c_lo, c_hi), (anchor + pull).rem_euclid(360.0))
        };
        let colour = status_colour(preferred, anchor, roles["accent"], &ink_grounds, polarity)?;
        let bright = emphasise(colour, &ink_grounds, polarity, None);
        roles.insert(name.into(), colour);
        roles.insert(format!("{name}_bright"), bright);
    }

    // Full on_* set.
    for (on_name, fill_name) in ON_PAIRS {
        roles.insert(on_name.into(), ink_on(roles[fill_name]));
    }

    // Polarity-aware ANSI 16-colour ramp.
    match polarity {
        Polarity::Dark => {
            roles.insert("color0".into(), roles["background_alt"]);
            roles.insert("color7".into(), roles["foreground"]);
            roles.insert("color15".into(), roles["foreground_bright"]);
        }
        Polarity::Light => {
            roles.insert("color0".into(), roles["foreground"]);
            let c7 = solve_contrast(mix(roles["foreground"], bg, 0.22), &every_ground, Polarity::Light, CONTRAST_TARGET);
            roles.insert("color7".into(), c7);
            roles.insert("color15".into(), roles["foreground_bright"]);
        }
    }
    roles.insert("color8".into(), roles["foreground_muted"]);
    roles.insert("color1".into(), roles["error"]);
    roles.insert("color9".into(), roles["error_bright"]);
    roles.insert("color2".into(), roles["success"]);
    roles.insert("color10".into(), roles["success_bright"]);
    roles.insert("color3".into(), roles["warning"]);
    roles.insert("color11".into(), roles["warning_bright"]);
    roles.insert("color4".into(), roles["accent"]);
    roles.insert("color12".into(), roles["accent_bright"]);
    roles.insert("color5".into(), roles["accent_alt"]);
    roles.insert("color13".into(), roles["accent_alt_bright"]);
    roles.insert("color6".into(), roles["border_active"]);
    roles.insert("color14".into(), roles["border_active_bright"]);

    let seed_share = fams.first().map(|f| f.share).unwrap_or(0.0);
    Ok(RampResult {
        roles,
        seed: (sh, sc, seed_share),
        status_source,
    })
}

pub fn interpret(analysis: &WallpaperAnalysis) -> Result<PaletteOutput> {
    let ramp = build_ramp(&analysis.families, analysis.polarity)?;
    let dark_roles = if analysis.polarity == Polarity::Dark {
        ramp.roles.clone()
    } else {
        build_ramp(&analysis.families, Polarity::Dark)?.roles
    };
    let swatches = extract_swatches(&analysis.families, &ramp.roles, analysis.polarity);
    Ok(PaletteOutput {
        roles: ramp.roles,
        dark_roles,
        notes: PaletteNotes {
            polarity: analysis.polarity,
            brightness: analysis.brightness,
            mean_l: analysis.mean_l,
            med_l: analysis.med_l,
            swatches,
            families_count: analysis.families.len(),
            seed: ramp.seed,
            status_source: ramp.status_source,
        },
    })
}

pub fn violations(roles: &BTreeMap<String, Rgb>, polarity: Polarity, prefix: &str) -> Vec<String> {
    let grounds = ["background", "background_alt", "surface", "surface_alt"];
    let inks = [
        "accent", "accent_bright", "accent_alt", "accent_alt_bright",
        "border_active", "border_active_bright",
        "error", "error_bright", "warning", "warning_bright",
        "success", "success_bright", "info", "info_bright",
        "extracted_1", "extracted_2", "extracted_3", "extracted_4", "extracted_5", "extracted_6",
    ];
    let mut found = Vec::new();
    for t in ["foreground", "foreground_bright", "foreground_muted"] {
        for g in grounds {
            let ratio = contrast(roles[t], roles[g]);
            if ratio < MIN_CONTRAST {
                found.push(format!("{prefix}{t} on {prefix}{g} {ratio:.2}:1"));
            }
        }
    }
    for i in inks {
        for g in &grounds[..2] {
            let ratio = contrast(roles[i], roles[*g]);
            if ratio < MIN_CONTRAST {
                found.push(format!("{prefix}{i} on {prefix}{g} {ratio:.2}:1"));
            }
        }
    }
    for (a, b) in ON_PAIRS {
        let ratio = contrast(roles[a], roles[b]);
        if ratio < MIN_CONTRAST {
            found.push(format!("{prefix}{a} on {prefix}{b} {ratio:.2}:1"));
        }
    }
    if contrast(roles["selection"], roles["background"]) < MIN_SELECTION_CONTRAST {
        found.push(format!("{prefix}selection invisible on {prefix}background"));
    }
    for name in ["accent", "accent_alt"] {
        let c = lch_rgb(roles[name]).c;
        if c > PIGMENT_MAX_C + 0.0005 {
            found.push(format!("{prefix}{name} chroma {c:.4} exceeds mineral cap {PIGMENT_MAX_C}"));
        }
    }
    for (name, anchor) in STATUS_ANCHORS {
        if delta_e(roles[name], roles["accent"]) < MIN_ACCENT_DISTANCE {
            found.push(format!("{prefix}{name} too close to {prefix}accent"));
        }
        let lch = lch_rgb(roles[name]);
        if lch.c < 0.08 || hue_offset(lch.h, anchor).abs() > STATUS_WINDOW {
            found.push(format!("{prefix}{name} hue {:.0}° / C {:.3} outside its anchor", lch.h, lch.c));
        }
    }
    let bg_l = lch_rgb(roles["background"]).l;
    let (lo, hi) = polarity.background_l_bounds();
    if bg_l < lo - 1e-9 || bg_l > hi + 1e-9 {
        found.push(format!("{prefix}background L {bg_l:.3} outside {polarity} bounds [{lo}, {hi}]"));
    }
    let mut ansi_inks: Vec<&str> = vec![
        "color1", "color2", "color3", "color4", "color5", "color6", "color8",
        "color9", "color10", "color11", "color12", "color13", "color14",
    ];
    match polarity {
        Polarity::Dark => ansi_inks.extend(["color7", "color15"]),
        Polarity::Light => ansi_inks.extend(["color0", "color7", "color15"]),
    }
    for slot in ansi_inks {
        let ratio = contrast(roles[slot], roles["background"]);
        if ratio < MIN_CONTRAST {
            found.push(format!("{prefix}{slot} on {prefix}background {ratio:.2}:1"));
        }
    }
    found
}

fn format_one_decimal(v: f64) -> String {
    let r = (v * 10.0).round_ties_even() / 10.0;
    let clean = if r == 0.0 { 0.0 } else { r };
    format!("{clean:.1}")
}

pub fn format_role(name: &str, rgb: Rgb) -> String {
    let hex = rgb.to_hex();
    let (h, l, s) = rgb_to_hls(rgb);
    let h_deg = (h * 360.0).round_ties_even() as i64;
    let s_pct = format_one_decimal(s * 100.0);
    let l_pct = format_one_decimal(l * 100.0);
    format!(
        "{name}=\"{hex}\"\n{name}_rgb=\"{},{},{}\"\n{name}_strip=\"{}\"\n{name}_hsl=\"{h_deg},{s_pct}%,{l_pct}%\"\n",
        rgb.0,
        rgb.1,
        rgb.2,
        &hex[1..]
    )
}

pub fn format_semantic_env(out: &PaletteOutput) -> String {
    let mut buf = String::with_capacity(9000);
    buf.push_str(&format!("polarity=\"{}\"\n", out.notes.polarity));
    buf.push_str(&format!("wallpaper_brightness=\"{:.4}\"\n", out.notes.brightness));
    buf.push_str(&format!("wallpaper_mean_l=\"{:.4}\"\n", out.notes.mean_l));
    buf.push_str(&format!("wallpaper_median_l=\"{:.4}\"\n", out.notes.med_l));
    buf.push_str(&format!("swatches=\"{}\"\n", out.notes.swatches.join(",")));
    for name in ORDER {
        buf.push_str(&format_role(name, out.roles[name]));
    }
    for name in DARK_ROLES {
        buf.push_str(&format_role(&format!("dark_{name}"), out.dark_roles[name]));
    }
    buf
}

/// Interpret a wallpaper file end-to-end and verify all invariants.
pub fn interpret_wallpaper(path: &Path) -> Result<PaletteOutput> {
    let analysis = analyse_wallpaper(path)?;
    let out = interpret(&analysis)?;
    let mut found = violations(&out.roles, out.notes.polarity, "");
    if out.notes.polarity == Polarity::Light {
        found.extend(violations(&out.dark_roles, Polarity::Dark, "dark_"));
    }
    if !found.is_empty() {
        bail!("palette guarantee broken: {}", found.join("; "));
    }
    Ok(out)
}

/// Build an environment key-value map directly from a `PaletteOutput` (avoids re-parsing `semantic.env`).
pub fn semantic_map(out: &PaletteOutput) -> BTreeMap<String, String> {
    parse_env_str(&format_semantic_env(out))
}

/// Parse shell-style `KEY="VALUE"` or `KEY=VALUE` lines into a map (preserving key casing).
pub fn parse_env_str(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let key = k.trim();
        if key.is_empty()
            || !key.bytes().enumerate().all(|(i, b)| {
                if i == 0 {
                    b.is_ascii_alphabetic() || b == b'_'
                } else {
                    b.is_ascii_alphanumeric() || b == b'_'
                }
            })
        {
            continue;
        }
        let val = v.trim();
        let unquoted = if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            &val[1..val.len() - 1]
        } else {
            val
        };
        map.insert(key.to_string(), unquoted.to_string());
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_dark_and_light_images_pass_all_invariants() {
        // Dark indigo synthetic wallpaper
        let dark = RgbImage::from_fn(320, 180, |x, _| {
            if x < 240 { image::Rgb([22, 34, 68]) } else { image::Rgb([190, 95, 60]) }
        });
        let px = pixels_from_rgb(&dark).unwrap();
        let analysis = analyse_pixels(&px);
        assert_eq!(analysis.polarity, Polarity::Dark);
        let out = interpret(&analysis).unwrap();
        assert!(violations(&out.roles, Polarity::Dark, "").is_empty());
        assert!(out.notes.swatches.len() >= 4);

        // Light warm botanical paper synthetic wallpaper
        let light = RgbImage::from_fn(320, 180, |x, _| {
            if x < 250 { image::Rgb([238, 234, 224]) } else { image::Rgb([76, 132, 92]) }
        });
        let px = pixels_from_rgb(&light).unwrap();
        let analysis = analyse_pixels(&px);
        assert_eq!(analysis.polarity, Polarity::Light);
        let out = interpret(&analysis).unwrap();
        assert!(violations(&out.roles, Polarity::Light, "").is_empty());
        assert!(violations(&out.dark_roles, Polarity::Dark, "dark_").is_empty());
    }

    #[test]
    fn achromatic_grey_wallpaper_passes_all_invariants() {
        let grey = RgbImage::from_pixel(320, 180, image::Rgb([210, 210, 210]));
        let analysis = analyse_pixels(&pixels_from_rgb(&grey).unwrap());
        assert_eq!(analysis.polarity, Polarity::Light);
        let out = interpret(&analysis).unwrap();
        assert!(violations(&out.roles, Polarity::Light, "").is_empty());
        assert!(violations(&out.dark_roles, Polarity::Dark, "dark_").is_empty());
    }
}

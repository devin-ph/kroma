//! Polarity-aware Washi & Shoji surface policy generator (DESIGN.md §3.1, ADR-0014).
//! Exact 1:1 port of `glass-policy.py`.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;

use crate::color::{POLARITY_THRESHOLD, Polarity};

const BLUR_VARIANTS: [&str; 4] = ["haze", "kawase", "gaussian", "none"];

#[derive(Debug, Clone)]
pub struct GlassOutput {
    pub polarity: Polarity,
    pub mode: String,
    pub luminance: f64,
    pub chroma: f64,
    pub washi_alpha: f64,
    pub veil_alpha: f64,
    pub grain_opacity: f64,
    pub scrim_alpha: f64,
    pub shadow_alpha: f64,
    pub border_alpha: f64,
    pub border_active_alpha: f64,
    pub blur_variant: String,
    pub blur_size: i32,
    pub blur_passes: i32,
    pub blur_noise: f64,
    pub bg_alpha: f64,
    pub surface_alpha: f64,
    pub popup_alpha: f64,
    pub discord_alpha: f64,
    pub spotify_alpha: f64,
    pub warnings: Vec<String>,
}

pub fn parse_kv_lowercase(text: &str) -> BTreeMap<String, String> {
    let mut kv = BTreeMap::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let val = v.trim().trim_matches('"').trim_matches('\'');
        kv.insert(k.trim().to_ascii_lowercase(), val.to_string());
    }
    kv
}

fn parse_rgb(raw: &str, fallback: [f64; 3]) -> ([f64; 3], bool) {
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() != 3 {
        return (fallback, false);
    }
    let mut rgb = [0.0; 3];
    for (i, part) in parts.iter().enumerate() {
        match part.trim().parse::<f64>() {
            Ok(v) if v.is_finite() && (0.0..=255.0).contains(&v) => rgb[i] = v,
            _ => return (fallback, false),
        }
    }
    (rgb, true)
}

fn resolve_polarity(
    override_polarity: Option<Polarity>,
    semantic: &BTreeMap<String, String>,
    bg_lum: f64,
) -> Polarity {
    if let Some(p) = override_polarity {
        return p;
    }
    if let Some(raw) = semantic.get("polarity").and_then(|s| Polarity::from_str_opt(s)) {
        return raw;
    }
    if let Some(raw) = semantic.get("wallpaper_brightness")
        && let Ok(b) = raw.parse::<f64>()
        && b.is_finite()
    {
        return if b >= POLARITY_THRESHOLD {
            Polarity::Light
        } else {
            Polarity::Dark
        };
    }
    if bg_lum >= 0.50 {
        Polarity::Light
    } else {
        Polarity::Dark
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round_ties_even() / 100.0
}

fn parse_float_override(
    policy: &BTreeMap<String, String>,
    warnings: &mut Vec<String>,
    keys: &[&str],
    default: f64,
    min_val: f64,
    max_val: f64,
) -> f64 {
    for &key in keys {
        if let Some(val_str) = policy.get(key)
            && !val_str.is_empty()
        {
            match val_str.parse::<f64>() {
                Ok(value) if value.is_finite() => {
                    if (min_val..=max_val).contains(&value) {
                        return value;
                    }
                    warnings.push(format!(
                        "{key}={value} out of bounds [{min_val}, {max_val}], clamping"
                    ));
                    return value.clamp(min_val, max_val);
                }
                _ => {
                    warnings.push(format!("invalid float for {key}='{val_str}', using {default}"));
                    return default;
                }
            }
        }
    }
    default
}

fn parse_int_override(
    policy: &BTreeMap<String, String>,
    warnings: &mut Vec<String>,
    keys: &[&str],
    default: i32,
    min_val: i32,
    max_val: i32,
) -> i32 {
    for &key in keys {
        if let Some(val_str) = policy.get(key)
            && !val_str.is_empty()
        {
            match val_str.parse::<i32>() {
                Ok(value) => {
                    if (min_val..=max_val).contains(&value) {
                        return value;
                    }
                    warnings.push(format!(
                        "{key}={value} out of bounds [{min_val}, {max_val}], clamping"
                    ));
                    return value.clamp(min_val, max_val);
                }
                Err(_) => {
                    warnings.push(format!("invalid int for {key}='{val_str}', using {default}"));
                    return default;
                }
            }
        }
    }
    default
}

pub fn compute_glass(
    semantic_text: &str,
    policy_text: Option<&str>,
    override_polarity: Option<Polarity>,
) -> GlassOutput {
    let semantic = parse_kv_lowercase(semantic_text);
    let policy = policy_text.map(parse_kv_lowercase).unwrap_or_default();
    let mut warnings = Vec::new();

    let (bg_rgb, bg_ok) = parse_rgb(
        semantic.get("background_rgb").map(String::as_str).unwrap_or("29,30,35"),
        [29.0, 30.0, 35.0],
    );
    let (accent_rgb, accent_ok) = parse_rgb(
        semantic.get("accent_rgb").map(String::as_str).unwrap_or("158,130,102"),
        [158.0, 130.0, 102.0],
    );
    let valid_signal =
        bg_ok && accent_ok && semantic.contains_key("background_rgb") && semantic.contains_key("accent_rgb");

    let lum = ((0.2126 * bg_rgb[0] + 0.7152 * bg_rgb[1] + 0.0722 * bg_rgb[2]) / 255.0).clamp(0.0, 1.0);
    let max_a = accent_rgb[0].max(accent_rgb[1]).max(accent_rgb[2]);
    let min_a = accent_rgb[0].min(accent_rgb[1]).min(accent_rgb[2]);
    let chroma = ((max_a - min_a) / 255.0).clamp(0.0, 1.0);
    let polarity = resolve_polarity(override_polarity, &semantic, lum);

    if !valid_signal {
        warnings.push("invalid palette signal; using baseline surface tiers".to_string());
    }

    let strength = if valid_signal {
        ((chroma - 0.15) / 0.55).clamp(0.0, 1.0)
    } else {
        0.5
    };

    let (
        auto_washi,
        auto_veil,
        auto_grain,
        auto_scrim,
        auto_shadow,
        auto_border,
        auto_border_active,
        auto_blur_variant,
        auto_blur_size,
        auto_blur_passes,
        auto_blur_noise,
    ) = match polarity {
        Polarity::Light => (
            round2(0.82 + 0.04 * strength),
            round2(0.72 + 0.05 * strength),
            0.035,
            0.44,
            0.16,
            0.22,
            0.48,
            "haze",
            if strength > 0.65 { 8 } else if strength > 0.25 { 7 } else { 6 },
            3,
            0.016,
        ),
        Polarity::Dark => (
            round2(0.88 + 0.04 * strength),
            round2(0.78 + 0.05 * strength),
            0.028,
            0.36,
            0.42,
            0.18,
            0.45,
            "haze",
            if strength > 0.65 { 7 } else if strength > 0.25 { 6 } else { 5 },
            3,
            0.018,
        ),
    };

    let auto_bg = auto_veil;
    let auto_popup = auto_washi;
    let auto_surface = round2((auto_veil + auto_washi) / 2.0);

    let mode = policy
        .get("mode")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "auto".to_string());

    let mut washi_val = auto_washi;
    let mut veil_val = auto_veil;
    let mut grain_val = auto_grain;
    let mut scrim_val = auto_scrim;
    let mut shadow_val = auto_shadow;
    let mut border_val = auto_border;
    let mut border_active_val = auto_border_active;
    let mut blur_variant_val = auto_blur_variant.to_string();
    let mut blur_size_val = auto_blur_size;
    let mut blur_passes_val = auto_blur_passes;
    let mut blur_noise_val = auto_blur_noise;
    let mut bg_val = auto_bg;
    let mut surface_val = auto_surface;
    let mut popup_val = auto_popup;

    if mode == "manual" {
        washi_val = parse_float_override(&policy, &mut warnings, &["washi_alpha", "popup_alpha", "alpha_popup"], auto_washi, 0.70, 1.00);
        veil_val = parse_float_override(&policy, &mut warnings, &["veil_alpha", "bg_alpha", "alpha_bg"], auto_veil, 0.40, 1.00);
        grain_val = parse_float_override(&policy, &mut warnings, &["grain_opacity"], auto_grain, 0.00, 0.15);
        scrim_val = parse_float_override(&policy, &mut warnings, &["scrim_alpha"], auto_scrim, 0.10, 0.85);
        shadow_val = parse_float_override(&policy, &mut warnings, &["shadow_alpha"], auto_shadow, 0.05, 0.80);
        border_val = parse_float_override(&policy, &mut warnings, &["border_alpha"], auto_border, 0.05, 0.60);
        border_active_val = parse_float_override(&policy, &mut warnings, &["border_active_alpha"], auto_border_active, 0.15, 1.00);
        blur_size_val = parse_int_override(&policy, &mut warnings, &["blur_size"], auto_blur_size, 1, 12);
        blur_passes_val = parse_int_override(&policy, &mut warnings, &["blur_passes"], auto_blur_passes, 1, 5);
        blur_noise_val = parse_float_override(&policy, &mut warnings, &["blur_noise"], auto_blur_noise, 0.00, 0.10);

        if let Some(raw_variant) = policy.get("blur_variant")
            && !raw_variant.is_empty()
        {
            let lower = raw_variant.to_ascii_lowercase();
            if BLUR_VARIANTS.contains(&lower.as_str()) {
                blur_variant_val = lower;
            } else {
                warnings.push(format!(
                    "unknown blur_variant='{lower}', using {auto_blur_variant}"
                ));
            }
        }

        bg_val = parse_float_override(&policy, &mut warnings, &["bg_alpha", "alpha_bg"], veil_val, 0.40, 1.00);
        popup_val = parse_float_override(&policy, &mut warnings, &["popup_alpha", "alpha_popup"], washi_val, 0.70, 1.00);
        surface_val = parse_float_override(
            &policy,
            &mut warnings,
            &["surface_alpha", "alpha_surface"],
            round2((bg_val + popup_val) / 2.0),
            0.40,
            1.00,
        );
    }

    let discord_alpha = 1.0 - (1.0 - bg_val).max(0.0).sqrt();
    let spotify_alpha = (surface_val + 0.05).min(1.0);

    GlassOutput {
        polarity,
        mode,
        luminance: lum,
        chroma,
        washi_alpha: washi_val,
        veil_alpha: veil_val,
        grain_opacity: grain_val,
        scrim_alpha: scrim_val,
        shadow_alpha: shadow_val,
        border_alpha: border_val,
        border_active_alpha: border_active_val,
        blur_variant: blur_variant_val,
        blur_size: blur_size_val,
        blur_passes: blur_passes_val,
        blur_noise: blur_noise_val,
        bg_alpha: bg_val,
        surface_alpha: surface_val,
        popup_alpha: popup_val,
        discord_alpha,
        spotify_alpha,
        warnings,
    }
}

pub fn format_glass_env(g: &GlassOutput) -> String {
    format!(
        "# Generated by kroma (Washi & Shoji Surface Policy)\n\
         # Signal: polarity={}, luminance={:.3}, chroma={:.3}, mode={}\n\
         WASHI_ALPHA={:.2}\n\
         VEIL_ALPHA={:.2}\n\
         GRAIN_OPACITY={:.3}\n\
         SCRIM_ALPHA={:.2}\n\
         SHADOW_ALPHA={:.2}\n\
         BORDER_ALPHA={:.2}\n\
         BORDER_ACTIVE_ALPHA={:.2}\n\
         BLUR_VARIANT={}\n\
         BLUR_SIZE={}\n\
         BLUR_PASSES={}\n\
         BLUR_NOISE={:.3}\n\
         GLASS_BG_ALPHA={:.2}\n\
         GLASS_SURFACE_ALPHA={:.2}\n\
         GLASS_POPUP_ALPHA={:.2}\n\
         GLASS_ALPHA_SURFACE={:.2}\n\
         GLASS_ALPHA_POPUP={:.2}\n\
         GLASS_BLUR_SIZE={}\n\
         GLASS_BLUR_PASSES={}\n\
         GLASS_DISCORD_ALPHA={:.2}\n\
         GLASS_SPOTIFY_ALPHA={:.2}\n",
        g.polarity,
        g.luminance,
        g.chroma,
        g.mode,
        g.washi_alpha,
        g.veil_alpha,
        g.grain_opacity,
        g.scrim_alpha,
        g.shadow_alpha,
        g.border_alpha,
        g.border_active_alpha,
        g.blur_variant,
        g.blur_size,
        g.blur_passes,
        g.blur_noise,
        g.bg_alpha,
        g.surface_alpha,
        g.popup_alpha,
        g.surface_alpha,
        g.popup_alpha,
        g.blur_size,
        g.blur_passes,
        g.discord_alpha,
        g.spotify_alpha,
    )
}

pub fn compute_glass_from_files(
    semantic_path: &Path,
    policy_path: Option<&Path>,
    override_polarity: Option<Polarity>,
) -> Result<GlassOutput> {
    let semantic_text = std::fs::read_to_string(semantic_path)?;
    let policy_text = match policy_path {
        Some(p) if p.exists() => Some(std::fs::read_to_string(p)?),
        _ => None,
    };
    Ok(compute_glass(&semantic_text, policy_text.as_deref(), override_polarity))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_dark_and_light_surface_policy() {
        let sem_dark = "polarity=\"dark\"\nbackground_rgb=\"29,30,35\"\naccent_rgb=\"180,90,60\"\n";
        let g = compute_glass(sem_dark, Some("mode=auto\n"), None);
        assert_eq!(g.polarity, Polarity::Dark);
        assert!((0.88..=0.92).contains(&g.washi_alpha));
        assert!((0.78..=0.83).contains(&g.veil_alpha));
        assert_eq!(g.blur_variant, "haze");

        let sem_light = "polarity=\"light\"\nbackground_rgb=\"240,238,232\"\naccent_rgb=\"70,120,90\"\n";
        let g = compute_glass(sem_light, Some("mode=auto\n"), None);
        assert_eq!(g.polarity, Polarity::Light);
        assert!((0.82..=0.86).contains(&g.washi_alpha));
        assert!((0.72..=0.77).contains(&g.veil_alpha));
    }

    #[test]
    fn manual_mode_clamps_out_of_bounds() {
        let sem = "polarity=\"dark\"\nbackground_rgb=\"29,30,35\"\naccent_rgb=\"180,90,60\"\n";
        let policy = "mode=manual\nbg_alpha=0.10\nblur_size=99\nblur_variant=invalid\n";
        let g = compute_glass(sem, Some(policy), None);
        assert_eq!(g.bg_alpha, 0.40);
        assert_eq!(g.blur_size, 12);
        assert_eq!(g.blur_variant, "haze");
        assert!(g.warnings.len() >= 3);
    }
}

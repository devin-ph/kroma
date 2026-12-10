//! Builtin & argv consumer reloaders, desktop notifications, and SDDM login-screen staging.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use image::codecs::jpeg::JpegEncoder;
use image::RgbImage;
use sha2::{Digest, Sha256};

use crate::backends::{command_exists, resolve_bin};
use crate::cache::{atomic_write, ensure_private_dir};
use crate::color::Polarity;
use crate::config::{KromaConfig, ResolvedPaths};
use crate::manifest::{Consumer, LOGIN_ROLES, LOGIN_SURFACE_KEYS, ReloadSpec, icon_theme_installed};
use crate::palette::{cover_resize_rgb, open_rgb_oriented, parse_env_str};

const ZEN_REQUEST: &[u8] = b"{\"version\":1,\"request\":\"apply-palette\"}\n";
const VSCODIUM_SETTLE_MS: u64 = 350;
const PORTAL_RESTART_SPACING_SECS: f64 = 3.0;

/// Synchronizes `gtk-theme` color-scheme changes with `vscodium` reloader thread.
#[derive(Default)]
pub struct ColorSchemeSync {
    state: Mutex<(bool, bool)>, // (done, flipped)
    cv: Condvar,
}

impl ColorSchemeSync {
    pub fn mark_done(&self, flipped: bool) {
        let mut guard = self.state.lock().unwrap();
        guard.0 = true;
        guard.1 = flipped;
        self.cv.notify_all();
    }

    pub fn wait_flipped(&self, timeout: Duration) -> bool {
        let guard = self.state.lock().unwrap();
        if guard.0 {
            return guard.1;
        }
        let (guard, _) = self.cv.wait_timeout_while(guard, timeout, |s| !s.0).unwrap();
        guard.1
    }
}

pub struct ReloadContext<'a> {
    pub config: &'a KromaConfig,
    pub paths: &'a ResolvedPaths,
    pub clock: Option<Instant>,
    pub scheme_sync: Arc<ColorSchemeSync>,
    pub file_only: bool,
}

pub fn process_running(name: &str) -> bool {
    // SAFETY: `getuid()` is always safe to call.
    let uid = unsafe { libc::getuid() }.to_string();
    Command::new("pgrep")
        .args(["-u", &uid, "-x", name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn committed_polarity(paths: &ResolvedPaths) -> Polarity {
    if let Ok(text) = fs::read_to_string(paths.generated_dir.join("palette.json"))
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(p) = val.get("polarity").and_then(|v| v.as_str()).and_then(Polarity::from_str_opt)
    {
        return p;
    }
    if let Ok(text) = fs::read_to_string(paths.generated_dir.join("semantic.env")) {
        let map = parse_env_str(&text);
        if let Some(p) = map.get("polarity").and_then(|v| Polarity::from_str_opt(v)) {
            return p;
        }
    }
    Polarity::Dark
}

/// Dispatch reload for a single consumer. Returns `Ok(true)` if reload ran, `Ok(false)` if skipped.
pub fn reload_one(consumer: &Consumer, ctx: &ReloadContext<'_>) -> Result<bool> {
    let Some(spec) = &consumer.reload else {
        return Ok(false);
    };
    if ctx.file_only {
        match spec {
            ReloadSpec::Builtin(name) if name == "login-screen" => {}
            _ => return Ok(false),
        }
    }
    if let Some(proc_name) = &consumer.process
        && !process_running(proc_name)
    {
        return Ok(false);
    }

    match spec {
        ReloadSpec::Argv(argv) => {
            // SAFETY: `getuid()` is always safe to call.
            let uid = unsafe { libc::getuid() }.to_string();
            let expanded: Vec<String> = argv
                .iter()
                .map(|a| a.replace("$UID", &uid))
                .collect();
            let Some((bin, args)) = expanded.split_first() else {
                return Ok(false);
            };
            let Some(exe) = resolve_bin(bin, &ctx.paths.home) else {
                return Ok(false);
            };
            let out = Command::new(&exe)
                .args(args)
                .stdin(Stdio::null())
                .output()
                .with_context(|| format!("failed to run `{}`", exe.display()))?;
            if !out.status.success() {
                bail!(
                    "{} reload failed: {}",
                    consumer.name,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(true)
        }
        ReloadSpec::Builtin(name) => match name.as_str() {
            "hyprland" => reload_hyprland(ctx),
            "spotify" => reload_spotify(ctx),
            "gtk-theme" => reload_gtk_theme(ctx),
            "vscodium" => reload_vscodium(consumer, ctx),
            "icon-theme" => reload_icon_theme(ctx),
            "cursor-theme" => reload_cursor_theme(ctx),
            "lxqt-portal" => reload_lxqt_portal(ctx),
            "login-screen" => reload_login_screen(ctx),
            "zen" => reload_zen(),
            other => bail!("unknown builtin reloader: {other:?}"),
        },
    }
}

fn reload_hyprland(ctx: &ReloadContext<'_>) -> Result<bool> {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none() || !command_exists("hyprctl") {
        return Ok(false);
    }
    let theme_lua = ctx.paths.xdg_config.join("hypr/theme.lua");
    if !theme_lua.is_file() {
        return Ok(false);
    }
    let colors_lua = ctx.paths.generated_dir.join("hyprland-colors.lua");
    let left_ms = match ctx.clock {
        Some(start) => {
            let elapsed = start.elapsed().as_millis() as i64;
            (ctx.config.wallpaper.transition_ms as i64 - elapsed).clamp(0, ctx.config.wallpaper.transition_ms as i64)
        }
        None => 0,
    };
    let expr = format!(
        "return dofile({:?}).apply({{ colors = {:?}, duration_ms = {} }})",
        theme_lua.to_string_lossy(),
        colors_lua.to_string_lossy(),
        left_ms
    );
    let out = Command::new("hyprctl")
        .args(["eval", &expr])
        .stdin(Stdio::null())
        .output()
        .context("failed to run hyprctl eval")?;
    if !out.status.success() {
        bail!("hyprctl eval failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(true)
}

fn reload_spotify(ctx: &ReloadContext<'_>) -> Result<bool> {
    let cfg = ctx.paths.xdg_config.join("spicetify/config-xpui.ini");
    if !cfg.is_file() || !command_exists("spicetify") {
        return Ok(false);
    }
    let text = fs::read_to_string(&cfg)?;
    let is_text_theme = text
        .lines()
        .any(|l| l.trim().starts_with("current_theme") && l.contains("text"));
    if !is_text_theme {
        return Ok(false);
    }
    let out = Command::new("spicetify")
        .args(["refresh", "--no-restart"])
        .stdin(Stdio::null())
        .output()
        .context("failed to run spicetify refresh")?;
    if !out.status.success() {
        bail!("spicetify refresh failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    if let Some(live_reload) = resolve_bin("spotify-live-reload", &ctx.paths.home)
        && process_running("spotify")
    {
        let _ = Command::new(live_reload)
            .stdin(Stdio::null())
            .output();
    }
    Ok(true)
}

fn gsettings_get(schema: &str, key: &str) -> Option<String> {
    let out = Command::new("gsettings")
        .args(["get", schema, key])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .trim_matches('\'')
            .trim_matches('"')
            .to_string(),
    )
}

fn gsettings_set(schema: &str, key: &str, value: &str) -> Result<()> {
    let out = Command::new("gsettings")
        .args(["set", schema, key, value])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to run gsettings set {key}"))?;
    if !out.status.success() {
        bail!(
            "gsettings set {key} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn reload_gtk_theme(ctx: &ReloadContext<'_>) -> Result<bool> {
    if !command_exists("gsettings") {
        ctx.scheme_sync.mark_done(false);
        return Ok(false);
    }
    let polarity = committed_polarity(ctx.paths);
    let target_scheme = match polarity {
        Polarity::Light => "prefer-light",
        Polarity::Dark => "prefer-dark",
    };

    let mut flipped = false;
    let current_scheme = gsettings_get("org.gnome.desktop.interface", "color-scheme");
    if current_scheme.as_deref() != Some(target_scheme) {
        if let Err(e) = gsettings_set("org.gnome.desktop.interface", "color-scheme", target_scheme) {
            ctx.scheme_sync.mark_done(false);
            return Err(e);
        }
        flipped = true;
    }
    ctx.scheme_sync.mark_done(flipped);

    let prefix = if ctx.paths.using_legacy_wallust_dir {
        "Wallust"
    } else {
        ctx.config.theme.name.as_str()
    };
    let dark_pair = [prefix.to_string(), format!("{prefix}-alt")];
    let light_pair = [format!("{prefix}-Light"), format!("{prefix}-Light-alt")];

    if let Some(current) = gsettings_get("org.gnome.desktop.interface", "gtk-theme") {
        let managed = dark_pair.contains(&current)
            || light_pair.contains(&current)
            || matches!(
                current.as_str(),
                "Wallust" | "Wallust-alt" | "Wallust-Light" | "Wallust-Light-alt"
            );
        if managed {
            let pair = match polarity {
                Polarity::Dark => &dark_pair,
                Polarity::Light => &light_pair,
            };
            let next = if current == pair[0] { &pair[1] } else { &pair[0] };
            let themes_dir = ctx.paths.xdg_data.join("themes");
            if themes_dir.join(next).join("gtk-3.0").is_dir() {
                gsettings_set("org.gnome.desktop.interface", "gtk-theme", next)?;
            } else if themes_dir.join(&pair[0]).join("gtk-3.0").is_dir() {
                gsettings_set("org.gnome.desktop.interface", "gtk-theme", &pair[0])?;
            }
        }
    }
    Ok(true)
}

fn reload_vscodium(consumer: &Consumer, ctx: &ReloadContext<'_>) -> Result<bool> {
    let flipped = ctx.scheme_sync.wait_flipped(Duration::from_secs(5));
    if ctx.clock.is_some() && !flipped {
        return Ok(false);
    }
    std::thread::sleep(Duration::from_millis(VSCODIUM_SETTLE_MS));
    let polarity = committed_polarity(ctx.paths);
    let targets = consumer.file_targets(&ctx.paths.xdg_config, Some(polarity));
    for target in targets {
        let abs = target.abs_path(&ctx.paths.xdg_config);
        if let Ok(bytes) = fs::read(&abs)
            && let Some(parent) = abs.parent()
        {
            atomic_write(parent, ".theme-", ".tmp", &abs, &bytes, 0o600)?;
        }
    }
    Ok(true)
}

fn reload_icon_theme(ctx: &ReloadContext<'_>) -> Result<bool> {
    if !command_exists("gsettings") {
        return Ok(false);
    }
    let path = ctx.paths.generated_dir.join("icon-theme");
    let Ok(raw) = fs::read_to_string(&path) else {
        return Ok(false);
    };
    let name = raw.trim();
    if !name.starts_with("Colloid") || !icon_theme_installed(name, &ctx.paths.xdg_data) {
        return Ok(false);
    }
    if gsettings_get("org.gnome.desktop.interface", "icon-theme").as_deref() == Some(name) {
        return Ok(false);
    }
    gsettings_set("org.gnome.desktop.interface", "icon-theme", name)?;
    Ok(true)
}

fn reload_cursor_theme(ctx: &ReloadContext<'_>) -> Result<bool> {
    let path = ctx.paths.generated_dir.join("cursor-theme");
    let Ok(raw) = fs::read_to_string(&path) else {
        return Ok(false);
    };
    let name = raw.trim();
    if !matches!(name, "Bibata-Modern-Classic" | "Bibata-Modern-Ice") {
        return Ok(false);
    }
    if !icon_theme_installed(name, &ctx.paths.xdg_data) {
        return Ok(false);
    }
    if command_exists("gsettings")
        && gsettings_get("org.gnome.desktop.interface", "cursor-theme").as_deref() != Some(name)
    {
        let _ = gsettings_set("org.gnome.desktop.interface", "cursor-theme", name);
    }
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() && command_exists("hyprctl") {
        let _ = Command::new("hyprctl")
            .args(["setcursor", name, "24"])
            .stdin(Stdio::null())
            .output();
    }
    let default_index = ctx.paths.xdg_data.join("icons/default/index.theme");
    let should_write = match fs::read_to_string(&default_index) {
        Err(_) => true,
        Ok(content) => {
            content.contains("install-icons-and-cursor")
                || content.contains("theme-update")
                || content.contains("kroma")
        }
    };
    if should_write && let Some(parent) = default_index.parent() {
        let _ = fs::create_dir_all(parent);
        let body = format!("# Managed by kroma\n[Icon Theme]\nInherits={name}\n");
        let _ = atomic_write(parent, ".cursor-", ".tmp", &default_index, body.as_bytes(), 0o644);
    }
    Ok(true)
}

fn reload_lxqt_portal(ctx: &ReloadContext<'_>) -> Result<bool> {
    if !command_exists("systemctl") {
        return Ok(false);
    }
    let unit = "xdg-desktop-portal-lxqt.service";
    let Ok(out) = Command::new("systemctl")
        .args(["--user", "show", "--property=MainPID", "--value", unit])
        .stdin(Stdio::null())
        .output()
    else {
        return Ok(false);
    };
    let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0);
    if pid == 0 {
        return Ok(false);
    }
    // Skip if portal currently has an open file dialog window.
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() && command_exists("hyprctl") {
        let Ok(clients_out) = Command::new("hyprctl")
            .args(["clients", "-j"])
            .stdin(Stdio::null())
            .output()
        else {
            return Ok(false);
        };
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(&clients_out.stdout) else {
            return Ok(false);
        };
        if val
            .as_array()
            .into_iter()
            .flatten()
            .any(|c| c.get("pid").and_then(|p| p.as_u64()) == Some(u64::from(pid)))
        {
            return Ok(false);
        }
    }

    let state_file = ctx.paths.state_dir.join("portal-restart.json");
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    if let Ok(text) = fs::read_to_string(&state_file)
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(prev) = val.get("at").and_then(|v| v.as_f64())
        && (now_secs - prev).abs() < PORTAL_RESTART_SPACING_SECS
    {
        return Ok(false);
    }

    let status = Command::new("systemctl")
        .args(["--user", "try-restart", unit])
        .stdin(Stdio::null())
        .status()?;
    if !status.success() {
        let _ = Command::new("systemctl")
            .args(["--user", "reset-failed", unit])
            .stdin(Stdio::null())
            .status();
        let _ = Command::new("systemctl")
            .args(["--user", "start", unit])
            .stdin(Stdio::null())
            .status();
    }
    let _ = ensure_private_dir(&ctx.paths.state_dir);
    let rec = serde_json::json!({ "at": now_secs });
    let _ = atomic_write(
        &ctx.paths.state_dir,
        ".portal-",
        ".json",
        &state_file,
        rec.to_string().as_bytes(),
        0o600,
    );
    Ok(true)
}

fn reload_zen() -> Result<bool> {
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return Ok(false);
    };
    let dir = PathBuf::from(runtime).join("zen-theme");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(false);
    };
    let mut ran = false;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("sock") {
            continue;
        }
        let Ok(mut stream) = UnixStream::connect(&path) else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(2500)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(2500)));
        if stream.write_all(ZEN_REQUEST).is_err() {
            continue;
        }
        let mut line = String::new();
        let mut reader = BufReader::new(stream);
        if reader.read_line(&mut line).is_ok() && !line.is_empty() {
            ran = true;
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line)
                && let Some(st) = val.get("status").and_then(|s| s.as_str())
                && !matches!(st, "applied" | "unchanged" | "skipped")
            {
                bail!("Zen receiver returned status={st}");
            }
        }
    }
    Ok(ran)
}

fn detect_login_size() -> (u32, u32) {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
        && command_exists("hyprctl")
        && let Ok(out) = Command::new("hyprctl")
            .args(["monitors", "-j"])
            .stdin(Stdio::null())
            .output()
        && out.status.success()
        && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
        && let Some((w, h)) = val
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| {
                let w = m.get("width")?.as_u64()? as u32;
                let h = m.get("height")?.as_u64()? as u32;
                if (16..=7680).contains(&w) && (16..=4320).contains(&h) {
                    Some((w, h))
                } else {
                    None
                }
            })
            .max_by_key(|&(w, h)| u64::from(w) * u64::from(h))
    {
        return (w, h);
    }
    (1920, 1080)
}

/// Fast box-approximated Gaussian blur (3 passes of separable box blur ≈ Gaussian) for login-screen bg.
fn blur_rgb_fast(img: &mut RgbImage, radius: u32) {
    if radius == 0 {
        return;
    }
    let (w, h) = (img.width() as usize, img.height() as usize);
    if w < 2 || h < 2 {
        return;
    }
    let r = (radius as usize).min(w.min(h) / 2);
    let mut tmp = vec![0u8; w * h * 3];
    let raw = img.as_mut();

    for _ in 0..3 {
        // Horizontal pass: raw -> tmp
        let win = (2 * r + 1) as u32;
        for y in 0..h {
            let row = y * w * 3;
            let mut acc = [0u32; 3];
            for dx in -(r as isize)..=(r as isize) {
                let x = dx.clamp(0, (w - 1) as isize) as usize;
                for c in 0..3 {
                    acc[c] += u32::from(raw[row + x * 3 + c]);
                }
            }
            for x in 0..w {
                for c in 0..3 {
                    tmp[row + x * 3 + c] = (acc[c] / win) as u8;
                }
                let out_x = (x as isize - r as isize).clamp(0, (w - 1) as isize) as usize;
                let in_x = (x as isize + r as isize + 1).clamp(0, (w - 1) as isize) as usize;
                for c in 0..3 {
                    acc[c] = acc[c] + u32::from(raw[row + in_x * 3 + c]) - u32::from(raw[row + out_x * 3 + c]);
                }
            }
        }
        // Vertical pass: tmp -> raw
        for x in 0..w {
            let mut acc = [0u32; 3];
            for dy in -(r as isize)..=(r as isize) {
                let y = dy.clamp(0, (h - 1) as isize) as usize;
                for c in 0..3 {
                    acc[c] += u32::from(tmp[(y * w + x) * 3 + c]);
                }
            }
            for y in 0..h {
                for c in 0..3 {
                    raw[(y * w + x) * 3 + c] = (acc[c] / win) as u8;
                }
                let out_y = (y as isize - r as isize).clamp(0, (h - 1) as isize) as usize;
                let in_y = (y as isize + r as isize + 1).clamp(0, (h - 1) as isize) as usize;
                for c in 0..3 {
                    acc[c] = acc[c] + u32::from(tmp[(in_y * w + x) * 3 + c]) - u32::from(tmp[(out_y * w + x) * 3 + c]);
                }
            }
        }
    }
}

fn reload_login_screen(ctx: &ReloadContext<'_>) -> Result<bool> {
    let spec_path = ctx.paths.generated_dir.join("login-screen.json");
    let Ok(text) = fs::read_to_string(&spec_path) else {
        return Ok(false);
    };
    let doc: serde_json::Value = serde_json::from_str(&text).context("invalid login-screen.json")?;
    let polarity = doc["polarity"]
        .as_str()
        .and_then(Polarity::from_str_opt)
        .context("invalid polarity in login-screen.json")?;
    let wp_path = PathBuf::from(
        doc["wallpaper"]["path"]
            .as_str()
            .context("missing wallpaper.path in login-screen.json")?,
    );
    if !wp_path.is_file() {
        return Ok(false);
    }

    let blur_size = doc["blur"]["size"].as_u64().unwrap_or(6) as u32;
    let blur_passes = doc["blur"]["passes"].as_u64().unwrap_or(3).min(5) as u32;
    let (w, h) = detect_login_size();

    let src = open_rgb_oriented(&wp_path)?;
    let mut img = cover_resize_rgb(&src, w, h)?;

    // Blur (downsample 2x for speed, blur, then upsample back if radius is large).
    let radius = (blur_size * (1u32 << blur_passes)) / 2;
    if radius > 6 {
        let half_w = (w / 2).max(16);
        let half_h = (h / 2).max(16);
        let mut small = cover_resize_rgb(&img, half_w, half_h)?;
        blur_rgb_fast(&mut small, (radius / 2).max(1));
        img = cover_resize_rgb(&small, w, h)?;
    } else {
        blur_rgb_fast(&mut img, radius);
    }

    // Polarity-aware treatment (contrast, brightness, vignette, deterministic paper grain).
    let (c_mul, b_mul, vig_strength, noise_amp) = match polarity {
        Polarity::Dark => (0.92f32, 0.90f32, 0.12f32, 0.012f32),
        Polarity::Light => (0.96f32, 1.00f32, 0.08f32, 0.010f32),
    };
    let seed_bytes = Sha256::digest(
        format!("{}:{}", doc["wallpaper"], polarity.as_str()).as_bytes(),
    );
    let mut rng_state = u64::from_le_bytes(seed_bytes[0..8].try_into().unwrap()) | 1;
    let (wf, hf) = (w as f32, h as f32);
    for (y, row) in img.enumerate_rows_mut() {
        let ny = (y as f32 / hf) * 2.0 - 1.0;
        for (x, _, px) in row {
            let nx = (x as f32 / wf) * 2.0 - 1.0;
            let vig = 1.0 - vig_strength * (nx * nx + ny * ny).min(1.5) * 0.5;
            // xorshift64*
            rng_state ^= rng_state >> 12;
            rng_state ^= rng_state << 25;
            rng_state ^= rng_state >> 27;
            let rnd = ((rng_state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 40) as f32 / 16_777_216.0) * 2.0 - 1.0;
            let grain = rnd * noise_amp * 255.0;
            for ch in 0..3 {
                let v = f32::from(px[ch]);
                let adj = ((v - 128.0) * c_mul + 128.0) * b_mul * vig + grain;
                px[ch] = adj.round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    let mut jpg_bytes = Vec::with_capacity(256 * 1024);
    JpegEncoder::new_with_quality(&mut jpg_bytes, 92).encode_image(&img)?;

    // Build theme.conf strictly matching kroma-sddm-sync contract.
    let mut conf = format!("[General]\npolarity={}\n", polarity.as_str());
    for role in LOGIN_ROLES {
        let hex = doc["roles"][role]
            .as_str()
            .with_context(|| format!("missing login role {role}"))?;
        conf.push_str(&format!("{role}={}\n", hex.to_ascii_lowercase()));
    }
    for key in LOGIN_SURFACE_KEYS {
        let val = doc["surface"][key]
            .as_f64()
            .with_context(|| format!("missing login surface {key}"))?;
        if key == "grain_opacity" {
            conf.push_str(&format!("{key}={val:.3}\n"));
        } else {
            conf.push_str(&format!("{key}={val:.2}\n"));
        }
    }

    let bg_sha = hex::encode(Sha256::digest(&jpg_bytes));
    let conf_sha = hex::encode(Sha256::digest(conf.as_bytes()));
    let checksum = format!("{bg_sha}  background.jpg\n{conf_sha}  theme.conf\n");

    let staging = ctx.paths.state_dir.join("sddm");
    ensure_private_dir(&staging)?;

    // Skip rewrite if all 3 staged files already match byte-for-byte.
    if fs::read(staging.join("checksum")).ok().as_deref() == Some(checksum.as_bytes())
        && fs::read(staging.join("theme.conf")).ok().as_deref() == Some(conf.as_bytes())
        && fs::read(staging.join("background.jpg")).ok().as_deref() == Some(jpg_bytes.as_slice())
    {
        return Ok(false);
    }

    atomic_write(&staging, ".bg-", ".jpg", &staging.join("background.jpg"), &jpg_bytes, 0o600)?;
    atomic_write(&staging, ".conf-", ".tmp", &staging.join("theme.conf"), conf.as_bytes(), 0o600)?;
    // Write checksum LAST so the root systemd path unit sees a complete staging!
    atomic_write(&staging, ".sum-", ".tmp", &staging.join("checksum"), checksum.as_bytes(), 0o600)?;
    Ok(true)
}

// -- desktop notifications (best-effort) ----------------------------------------------------

pub fn notify(paths: &ResolvedPaths, urgency: &str, title: &str, body: &str, track_error: bool) {
    if !command_exists("notify-send") {
        return;
    }
    let nid_file = paths.state_dir.join("last-error-nid");
    let mut cmd = Command::new("notify-send");
    cmd.args(["-u", urgency, "-a", "kroma"]);
    if track_error {
        cmd.arg("-p");
        if let Ok(prev) = fs::read_to_string(&nid_file)
            && let Ok(id) = prev.trim().parse::<u32>()
        {
            cmd.args(["-r", &id.to_string()]);
        }
    }
    cmd.arg(title).arg(body).stdin(Stdio::null());
    if let Ok(out) = cmd.output()
        && track_error
        && out.status.success()
    {
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if id.parse::<u32>().is_ok() {
            let _ = ensure_private_dir(&paths.state_dir);
            let _ = fs::write(&nid_file, format!("{id}\n"));
        }
    }
}

pub fn clear_error_notification(paths: &ResolvedPaths) {
    let nid_file = paths.state_dir.join("last-error-nid");
    let Ok(prev) = fs::read_to_string(&nid_file) else {
        return;
    };
    let _ = fs::remove_file(&nid_file);
    if let Ok(id) = prev.trim().parse::<u32>()
        && command_exists("gdbus")
    {
        let _ = Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.freedesktop.Notifications",
                "--object-path",
                "/org/freedesktop/Notifications",
                "--method",
                "org.freedesktop.Notifications.CloseNotification",
                &id.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

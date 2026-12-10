//! Pluggable wallpaper daemon backends (`awww`, `swww`, `hyprpaper`, `swaybg`, `feh`, `none`, `auto`).

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::WallpaperConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Awww,
    Swww,
    Hyprpaper,
    Swaybg,
    Feh,
    None,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BackendKind::Awww => "awww",
            BackendKind::Swww => "swww",
            BackendKind::Hyprpaper => "hyprpaper",
            BackendKind::Swaybg => "swaybg",
            BackendKind::Feh => "feh",
            BackendKind::None => "none",
        }
    }
}

pub fn command_exists(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(bin).is_file())
}

/// Resolve an executable in `PATH` or fallback to `$HOME/.local/bin/<bin>`.
pub fn resolve_bin(bin: &str, home: &Path) -> Option<std::path::PathBuf> {
    let p = Path::new(bin);
    if bin.contains('/') {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(bin);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let local_bin = home.join(".local/bin").join(bin);
    local_bin.is_file().then_some(local_bin)
}

fn daemon_responds(bin: &str) -> bool {
    command_exists(bin)
        && Command::new(bin)
            .arg("query")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

pub fn resolve_backend(requested: &str) -> Result<BackendKind> {
    match requested.trim().to_ascii_lowercase().as_str() {
        "awww" => Ok(BackendKind::Awww),
        "swww" => Ok(BackendKind::Swww),
        "hyprpaper" => Ok(BackendKind::Hyprpaper),
        "swaybg" => Ok(BackendKind::Swaybg),
        "feh" => Ok(BackendKind::Feh),
        "none" => Ok(BackendKind::None),
        "auto" | "" => {
            if daemon_responds("awww") {
                return Ok(BackendKind::Awww);
            }
            if daemon_responds("swww") {
                return Ok(BackendKind::Swww);
            }
            if command_exists("awww") {
                return Ok(BackendKind::Awww);
            }
            if command_exists("swww") {
                return Ok(BackendKind::Swww);
            }
            if command_exists("hyprpaper") && command_exists("hyprctl") {
                return Ok(BackendKind::Hyprpaper);
            }
            if command_exists("swaybg") {
                return Ok(BackendKind::Swaybg);
            }
            if command_exists("feh") {
                return Ok(BackendKind::Feh);
            }
            Ok(BackendKind::None)
        }
        other => bail!("unknown wallpaper backend: {other:?}"),
    }
}

/// Detect highest active Hyprland monitor refresh rate (fallback 60 Hz).
pub fn detect_fps() -> u32 {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none() || !command_exists("hyprctl") {
        return 60;
    }
    let Ok(out) = Command::new("hyprctl")
        .args(["monitors", "-j"])
        .stdin(Stdio::null())
        .output()
    else {
        return 60;
    };
    if !out.status.success() {
        return 60;
    }
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return 60;
    };
    val.as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m.get("refreshRate").and_then(|r| r.as_f64()))
        .map(|r| r.round() as u32)
        .filter(|&hz| (30..=500).contains(&hz))
        .max()
        .unwrap_or(60)
}

/// Preflight check that the wallpaper daemon is ready before committing live consumers.
pub fn preflight(backend: BackendKind) -> Result<()> {
    match backend {
        BackendKind::Awww | BackendKind::Swww => {
            let bin = backend.as_str();
            let status = Command::new(bin)
                .arg("query")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .with_context(|| format!("failed to run `{bin} query`"))?;
            if !status.status.success() {
                bail!(
                    "{bin} daemon not ready: {}",
                    String::from_utf8_lossy(&status.stderr).trim()
                );
            }
            Ok(())
        }
        BackendKind::None | BackendKind::Hyprpaper | BackendKind::Swaybg | BackendKind::Feh => Ok(()),
    }
}

/// Wait up to `timeout_secs` for the wallpaper daemon to come online (used on session restore).
pub fn wait_ready(backend: BackendKind, timeout_secs: f64) -> bool {
    match backend {
        BackendKind::Awww | BackendKind::Swww => {
            let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs);
            while Instant::now() < deadline {
                if preflight(backend).is_ok() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            false
        }
        _ => true,
    }
}

/// Apply `wallpaper` using the resolved backend (`immediate = true` skips animation).
pub fn apply_wallpaper(
    backend: BackendKind,
    wallpaper: &Path,
    cfg: &WallpaperConfig,
    immediate: bool,
) -> Result<()> {
    match backend {
        BackendKind::Awww | BackendKind::Swww => {
            let bin = backend.as_str();
            let mut cmd = Command::new(bin);
            cmd.arg("img").arg(wallpaper);
            if immediate {
                cmd.args(["--transition-type", "none"]);
            } else {
                let dur = format!("{:.2}", cfg.transition_ms as f64 / 1000.0);
                let fps = detect_fps().to_string();
                cmd.args([
                    "--transition-type",
                    "wave",
                    "--transition-angle",
                    "30",
                    "--transition-wave",
                    "42,22",
                    "--transition-step",
                    "24",
                    "--transition-duration",
                    &dur,
                    "--transition-fps",
                    &fps,
                    "--transition-bezier",
                    &cfg.bezier,
                ]);
            }
            let out = cmd
                .stdin(Stdio::null())
                .output()
                .with_context(|| format!("failed to run `{bin} img`"))?;
            if !out.status.success() {
                bail!(
                    "`{bin} img` failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(())
        }
        BackendKind::Hyprpaper => {
            let wp = wallpaper.to_string_lossy();
            let _ = Command::new("hyprctl")
                .args(["hyprpaper", "preload", &wp])
                .stdin(Stdio::null())
                .output();
            let out = Command::new("hyprctl")
                .args(["hyprpaper", "wallpaper", &format!(",{wp}")])
                .stdin(Stdio::null())
                .output()
                .context("failed to run `hyprctl hyprpaper wallpaper`")?;
            if !out.status.success() {
                bail!("hyprpaper failed: {}", String::from_utf8_lossy(&out.stderr).trim());
            }
            Ok(())
        }
        BackendKind::Swaybg => {
            let _ = Command::new("pkill")
                .args(["-x", "swaybg"])
                .stdin(Stdio::null())
                .status();
            Command::new("swaybg")
                .args(["-i", &wallpaper.to_string_lossy(), "-m", "fill"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("failed to spawn swaybg")?;
            Ok(())
        }
        BackendKind::Feh => {
            let out = Command::new("feh")
                .arg("--bg-fill")
                .arg(wallpaper)
                .stdin(Stdio::null())
                .output()
                .context("failed to run `feh --bg-fill`")?;
            if !out.status.success() {
                bail!("feh failed: {}", String::from_utf8_lossy(&out.stderr).trim());
            }
            Ok(())
        }
        BackendKind::None => Ok(()),
    }
}

/// Verify `awww` / `swww` displays `wallpaper` on every output within `deadline_secs` (replaces `verify-awww.py`).
pub fn verify_displayed(backend: BackendKind, wallpaper: &Path, deadline_secs: f64) -> Result<()> {
    let bin = match backend {
        BackendKind::Awww => "awww",
        BackendKind::Swww => "swww",
        _ => return Ok(()),
    };
    let target = std::fs::canonicalize(wallpaper).unwrap_or_else(|_| wallpaper.to_path_buf());
    let deadline = Instant::now() + Duration::from_secs_f64(deadline_secs);
    loop {
        if let Ok(out) = Command::new(bin)
            .args(["query", "-j"])
            .stdin(Stdio::null())
            .output()
            && out.status.success()
            && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
            && awww_json_matches(&val, &target)
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "Wallpaper daemon ({bin}) did not show {} on every output within {deadline_secs:.1} s.",
                target.display()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn awww_json_matches(data: &serde_json::Value, expected: &Path) -> bool {
    let Some(obj) = data.as_object() else {
        return false;
    };
    let mut images = Vec::new();
    for outputs in obj.values() {
        if let Some(arr) = outputs.as_array() {
            for output in arr {
                let img = output
                    .get("displaying")
                    .and_then(|d| d.get("image"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("");
                images.push(img);
            }
        }
    }
    !images.is_empty()
        && images.iter().all(|img| {
            !img.is_empty()
                && std::fs::canonicalize(img)
                    .map(|p| p == expected)
                    .unwrap_or(false)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_explicit_backends() {
        assert_eq!(resolve_backend("awww").unwrap(), BackendKind::Awww);
        assert_eq!(resolve_backend("none").unwrap(), BackendKind::None);
        assert_eq!(resolve_backend("feh").unwrap(), BackendKind::Feh);
        assert!(resolve_backend("bogus").is_err());
    }
}

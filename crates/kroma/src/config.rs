//! XDG-compliant path resolution and `config.toml` loading for `kroma`.

use std::env;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct KromaConfig {
    pub paths: PathsConfig,
    pub wallpaper: WallpaperConfig,
    pub theme: ThemeConfig,
    pub cache: CacheConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PathsConfig {
    pub wallpapers: String,
    pub generated: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WallpaperConfig {
    pub backend: String,
    pub transition_ms: u64,
    pub midpoint_ms: u64,
    pub wallpaper_lag_ms: i64,
    pub bezier: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheConfig {
    /// 0 = auto: clamp(1, 4, cpus / 2)
    pub max_workers: usize,
    pub battery_aware: bool,
}

impl Default for PathsConfig {
    fn default() -> Self {
        Self {
            wallpapers: "~/Pictures/Wallpapers".to_string(),
            generated: "~/.config/theme-generated".to_string(),
        }
    }
}

impl Default for WallpaperConfig {
    fn default() -> Self {
        Self {
            backend: "auto".to_string(),
            transition_ms: 1050,
            midpoint_ms: 320,
            wallpaper_lag_ms: -70,
            bezier: "0.33,0.0,0.18,1.0".to_string(),
        }
    }
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            name: "Kroma".to_string(),
        }
    }
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_workers: 0,
            battery_aware: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedPaths {
    pub home: PathBuf,
    pub xdg_config: PathBuf,
    pub xdg_cache: PathBuf,
    pub xdg_state: PathBuf,
    pub xdg_data: PathBuf,
    /// Active config root (`~/.config/kroma`, falling back to `~/.config/wallust` if needed).
    pub config_dir: PathBuf,
    pub using_legacy_wallust_dir: bool,
    pub manifest: PathBuf,
    pub glass_policy: PathBuf,
    pub templates_dir: PathBuf,
    pub generated_dir: PathBuf,
    pub wallpapers_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub palette_cache_dir: PathBuf,
    pub thumbs_dir: PathBuf,
    pub state_dir: PathBuf,
}

pub fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn expand_tilde(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        home.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(raw)
    }
}

fn xdg_dir(env_var: &str, fallback_rel: &str, home: &Path) -> PathBuf {
    env::var_os(env_var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(fallback_rel))
}

impl ResolvedPaths {
    pub fn discover(config: &KromaConfig) -> Self {
        let home = home_dir();
        let xdg_config = xdg_dir("XDG_CONFIG_HOME", ".config", &home);
        let xdg_cache = xdg_dir("XDG_CACHE_HOME", ".cache", &home);
        let xdg_state = xdg_dir("XDG_STATE_HOME", ".local/state", &home);
        let xdg_data = xdg_dir("XDG_DATA_HOME", ".local/share", &home);

        let kroma_dir = xdg_config.join("kroma");
        let legacy_dir = xdg_config.join("wallust");
        let (config_dir, using_legacy_wallust_dir) =
            if kroma_dir.join("consumers.toml").is_file() || !legacy_dir.join("consumers.toml").is_file() {
                (kroma_dir, false)
            } else {
                (legacy_dir, true)
            };

        let templates_dir = if config_dir.join("templates").is_dir() {
            config_dir.join("templates")
        } else if config_dir.join("semantic-templates").is_dir() {
            config_dir.join("semantic-templates")
        } else {
            config_dir.join("templates")
        };

        let cache_dir = xdg_cache.join("kroma");
        let state_dir = xdg_state.join("kroma");

        Self {
            manifest: config_dir.join("consumers.toml"),
            glass_policy: config_dir.join("glass-policy.conf"),
            templates_dir,
            generated_dir: expand_tilde(&config.paths.generated, &home),
            wallpapers_dir: expand_tilde(&config.paths.wallpapers, &home),
            palette_cache_dir: cache_dir.join("palette-cache"),
            thumbs_dir: cache_dir.join("thumbs"),
            cache_dir,
            state_dir,
            home,
            xdg_config,
            xdg_cache,
            xdg_state,
            xdg_data,
            config_dir,
            using_legacy_wallust_dir,
        }
    }
}

pub fn load_config() -> Result<(KromaConfig, ResolvedPaths)> {
    let home = home_dir();
    let xdg_config = xdg_dir("XDG_CONFIG_HOME", ".config", &home);
    let config_file = xdg_config.join("kroma").join("config.toml");
    let config = if config_file.is_file() {
        let raw = std::fs::read_to_string(&config_file)
            .with_context(|| format!("failed to read {}", config_file.display()))?;
        toml::from_str::<KromaConfig>(&raw)
            .with_context(|| format!("invalid TOML in {}", config_file.display()))?
    } else {
        KromaConfig::default()
    };
    let paths = ResolvedPaths::discover(&config);
    Ok((config, paths))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_roundtrips_toml() {
        let cfg = KromaConfig::default();
        let text = toml::to_string_pretty(&cfg).unwrap();
        let parsed: KromaConfig = toml::from_str(&text).unwrap();
        assert_eq!(parsed.theme.name, "Kroma");
        assert_eq!(parsed.wallpaper.transition_ms, 1050);
        assert_eq!(parsed.wallpaper.midpoint_ms, 320);
        assert_eq!(parsed.wallpaper.wallpaper_lag_ms, -70);
    }

    #[test]
    fn tilde_expansion_works() {
        let h = PathBuf::from("/home/alice");
        assert_eq!(expand_tilde("~/Pictures/Wallpapers", &h), PathBuf::from("/home/alice/Pictures/Wallpapers"));
        assert_eq!(expand_tilde("~", &h), PathBuf::from("/home/alice"));
        assert_eq!(expand_tilde("/opt/wp", &h), PathBuf::from("/opt/wp"));
    }
}

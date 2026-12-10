//! Consumer manifest (`consumers.toml`) parser, `${role}` template renderer, and pipeline outputs.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::Deserialize;

use crate::color::{Polarity, Rgb, lab_dist, lab_rgb, lch_lab};

pub const PIPELINE_OUTPUTS: [&str; 6] = [
    "semantic.env",
    "glass.env",
    "palette.json",
    "icon-theme",
    "cursor-theme",
    "login-screen.json",
];

pub const LOGIN_ROLES: [&str; 11] = [
    "background",
    "surface",
    "foreground",
    "foreground_bright",
    "foreground_muted",
    "accent",
    "accent_alt",
    "on_accent",
    "border_active",
    "error",
    "shadow",
];

pub const LOGIN_SURFACE_KEYS: [&str; 4] = [
    "scrim_alpha",
    "washi_alpha",
    "veil_alpha",
    "grain_opacity",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Animate,
    Midpoint,
    Post,
    OnLaunch,
}

impl Phase {
    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "animate" => Ok(Phase::Animate),
            "midpoint" => Ok(Phase::Midpoint),
            "post" => Ok(Phase::Post),
            "on-launch" => Ok(Phase::OnLaunch),
            other => bail!("invalid phase: {other:?}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidatorKind {
    Lua,
    Toml,
    Ini,
    Css,
    Kvantum,
    Json,
    None,
}

impl ValidatorKind {
    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "lua" => Ok(ValidatorKind::Lua),
            "toml" => Ok(ValidatorKind::Toml),
            "ini" => Ok(ValidatorKind::Ini),
            "css" => Ok(ValidatorKind::Css),
            "kvantum" => Ok(ValidatorKind::Kvantum),
            "json" => Ok(ValidatorKind::Json),
            "none" => Ok(ValidatorKind::None),
            other => bail!("invalid validator: {other:?}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    Atomic,
    BetterDiscord,
    KvantumGeneration,
}

impl WriteMode {
    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "atomic" => Ok(WriteMode::Atomic),
            "betterdiscord" => Ok(WriteMode::BetterDiscord),
            "kvantum-generation" => Ok(WriteMode::KvantumGeneration),
            other => bail!("invalid write mode: {other:?}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadSpec {
    Builtin(String),
    Argv(Vec<String>),
}

#[derive(Debug, Clone)]
pub struct Target {
    pub path: PathBuf,
    pub when: Option<PathBuf>,
    pub write: WriteMode,
    pub template: Option<String>,
    pub polarity: Option<Polarity>,
}

impl Target {
    pub fn configured(&self, xdg_config: &Path, polarity: Option<Polarity>) -> bool {
        if let (Some(req), Some(cur)) = (self.polarity, polarity)
            && req != cur
        {
            return false;
        }
        if let Some(when_rel) = &self.when {
            return xdg_config.join(when_rel).is_dir();
        }
        true
    }

    pub fn abs_path(&self, xdg_config: &Path) -> PathBuf {
        xdg_config.join(&self.path)
    }
}

#[derive(Debug, Clone)]
pub struct Consumer {
    pub name: String,
    pub templates: Vec<String>,
    pub targets: Vec<Target>,
    pub required: bool,
    pub validator: ValidatorKind,
    pub phase: Phase,
    pub reload: Option<ReloadSpec>,
    pub process: Option<String>,
}

impl Consumer {
    pub fn file_targets(&self, xdg_config: &Path, polarity: Option<Polarity>) -> Vec<&Target> {
        self.targets
            .iter()
            .filter(|t| t.write != WriteMode::KvantumGeneration && t.configured(xdg_config, polarity))
            .collect()
    }

    pub fn kvantum_targets(&self, xdg_config: &Path) -> Vec<&Target> {
        self.targets
            .iter()
            .filter(|t| t.write == WriteMode::KvantumGeneration && t.configured(xdg_config, None))
            .collect()
    }

    pub fn is_pipeline_only(&self) -> bool {
        self.templates.iter().all(|t| PIPELINE_OUTPUTS.contains(&t.as_str()))
    }
}

#[derive(Deserialize)]
struct RawManifest {
    #[serde(default)]
    consumer: Vec<RawConsumer>,
}

#[derive(Deserialize)]
struct RawConsumer {
    name: String,
    template: StringOrVec,
    targets: Vec<RawTarget>,
    required: bool,
    validator: String,
    phase: String,
    reload: Option<StringOrVec>,
    process: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawTarget {
    Path(String),
    Table(RawTargetTable),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTargetTable {
    path: String,
    when: Option<String>,
    write: Option<String>,
    template: Option<String>,
    polarity: Option<String>,
}

fn validate_rel_path(raw: &str, field: &str) -> Result<PathBuf> {
    if raw.is_empty() || raw.starts_with('/') || raw.starts_with('~') {
        bail!("{field} must be relative to XDG_CONFIG_HOME: {raw:?}");
    }
    let p = PathBuf::from(raw);
    for comp in p.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
            bail!("{field} must not escape XDG_CONFIG_HOME: {raw:?}");
        }
    }
    Ok(p)
}

pub fn load_manifest(path: &Path) -> Result<Vec<Consumer>> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("cannot read manifest {}", path.display()))?;
    parse_manifest(&text)
}

pub fn parse_manifest(text: &str) -> Result<Vec<Consumer>> {
    let raw: RawManifest = toml::from_str(text).context("invalid consumers.toml")?;
    let mut out = Vec::with_capacity(raw.consumer.len());
    let mut seen_names = HashSet::new();

    for c in raw.consumer {
        if !seen_names.insert(c.name.clone()) {
            bail!("duplicate consumer name: {:?}", c.name);
        }
        let templates = match c.template {
            StringOrVec::One(s) => vec![s],
            StringOrVec::Many(v) => v,
        };
        if templates.is_empty() {
            bail!("consumer {:?} has no templates", c.name);
        }
        let validator = ValidatorKind::parse(&c.validator)?;
        let phase = Phase::parse(&c.phase)?;

        if validator == ValidatorKind::Kvantum {
            let has_svg = templates.iter().any(|t| t.ends_with(".svg"));
            let has_kv = templates.iter().any(|t| t.ends_with(".kvconfig"));
            if templates.len() != 2 || !has_svg || !has_kv {
                bail!("kvantum consumer {:?} must have 1 .svg and 1 .kvconfig template", c.name);
            }
        }

        let mut targets = Vec::with_capacity(c.targets.len());
        for t in c.targets {
            match t {
                RawTarget::Path(p) => {
                    let template = if templates.len() == 1 {
                        Some(templates[0].clone())
                    } else {
                        bail!("consumer {:?} has multiple templates; target {p:?} must specify `template`", c.name);
                    };
                    targets.push(Target {
                        path: validate_rel_path(&p, "path")?,
                        when: None,
                        write: WriteMode::Atomic,
                        template,
                        polarity: None,
                    });
                }
                RawTarget::Table(tbl) => {
                    let write = match tbl.write.as_deref() {
                        Some(w) => WriteMode::parse(w)?,
                        None => WriteMode::Atomic,
                    };
                    let polarity = match tbl.polarity.as_deref() {
                        Some(s) => Some(
                            Polarity::from_str_opt(s)
                                .ok_or_else(|| anyhow::anyhow!("polarity must be light or dark, got {s:?}"))?,
                        ),
                        None => None,
                    };
                    let template = if write == WriteMode::KvantumGeneration {
                        if tbl.template.is_some() {
                            bail!("kvantum-generation target must not set `template`");
                        }
                        None
                    } else if let Some(tpl) = tbl.template {
                        if !templates.contains(&tpl) {
                            bail!("target references unknown template {tpl:?} in consumer {:?}", c.name);
                        }
                        Some(tpl)
                    } else if templates.len() == 1 {
                        Some(templates[0].clone())
                    } else {
                        bail!("consumer {:?} has multiple templates; target must specify `template`", c.name);
                    };
                    targets.push(Target {
                        path: validate_rel_path(&tbl.path, "path")?,
                        when: match tbl.when {
                            Some(w) => Some(validate_rel_path(&w, "when")?),
                            None => None,
                        },
                        write,
                        template,
                        polarity,
                    });
                }
            }
        }

        let reload = match c.reload {
            None => None,
            Some(StringOrVec::One(s)) => Some(ReloadSpec::Builtin(s)),
            Some(StringOrVec::Many(v)) => {
                if v.is_empty() {
                    bail!("empty reload argv in consumer {:?}", c.name);
                }
                Some(ReloadSpec::Argv(v))
            }
        };

        out.push(Consumer {
            name: c.name,
            templates,
            targets,
            required: c.required,
            validator,
            phase,
            reload,
            process: c.process,
        });
    }

    Ok(out)
}

/// Build the full template substitution dictionary (`semantic | glass` + `color_scheme` + `*_ALPHA_HEX`).
pub fn build_template_values(
    semantic: &BTreeMap<String, String>,
    glass: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut values = semantic.clone();
    for (k, v) in glass {
        values.insert(k.clone(), v.clone());
    }
    let polarity = semantic
        .get("polarity")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "dark".to_string());
    values.insert(
        "color_scheme".to_string(),
        if polarity == "light" { "prefer-light" } else { "prefer-dark" }.to_string(),
    );
    for (k, v) in glass {
        if k.ends_with("_ALPHA")
            && let Ok(alpha) = v.parse::<f64>()
        {
            let byte = (alpha.clamp(0.0, 1.0) * 255.0).round_ties_even() as u8;
            values.insert(format!("{k}_HEX"), format!("{byte:02x}"));
        }
    }
    values
}

/// Expand `${key}` tokens in `source` using `values`. Errors on any unknown role.
pub fn render_template(source: &str, values: &BTreeMap<String, String>, name: &str) -> Result<String> {
    let re = Regex::new(r"\$\{([A-Za-z_0-9]+)\}").expect("valid regex");
    let mut unknown: Option<String> = None;
    let rendered = re.replace_all(source, |caps: &regex::Captures| {
        let key = &caps[1];
        if let Some(val) = values.get(key) {
            val.clone()
        } else {
            if unknown.is_none() {
                unknown = Some(key.to_string());
            }
            String::new()
        }
    });
    if let Some(key) = unknown {
        bail!("Unknown role {key} in {name}");
    }
    Ok(rendered.into_owned())
}

/// Build `login-screen.json` from `palette.json` document and wallpaper metadata.
pub fn login_screen_document(palette_doc: &serde_json::Value, wallpaper: &Path) -> Result<serde_json::Value> {
    let real = fs::canonicalize(wallpaper).unwrap_or_else(|_| wallpaper.to_path_buf());
    let meta = fs::metadata(&real)
        .with_context(|| format!("cannot stat wallpaper {}", real.display()))?;
    let mtime_ns = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();

    let mut roles = serde_json::Map::new();
    let src_roles = palette_doc["roles"]
        .as_object()
        .context("palette.json missing roles")?;
    for key in LOGIN_ROLES {
        let val = src_roles
            .get(key)
            .and_then(|v| v.as_str())
            .with_context(|| format!("palette.json missing login role {key}"))?;
        roles.insert(key.to_string(), serde_json::Value::String(val.to_string()));
    }

    let mut surface = serde_json::Map::new();
    let src_surface = palette_doc["surface"]
        .as_object()
        .context("palette.json missing surface")?;
    for key in LOGIN_SURFACE_KEYS {
        let val = src_surface
            .get(key)
            .cloned()
            .with_context(|| format!("palette.json missing login surface {key}"))?;
        surface.insert(key.to_string(), val);
    }

    Ok(serde_json::json!({
        "polarity": palette_doc["polarity"],
        "roles": roles,
        "surface": surface,
        "blur": {
            "size": src_surface.get("blur_size").cloned().unwrap_or(serde_json::json!(6)),
            "passes": src_surface.get("blur_passes").cloned().unwrap_or(serde_json::json!(3)),
        },
        "wallpaper": {
            "path": real.to_string_lossy(),
            "size": meta.len(),
            "mtime_ns": mtime_ns,
        }
    }))
}

const COLLOID_COLOURS: [(&str, Rgb); 9] = [
    ("", Rgb(0x52, 0x94, 0xe2)),       // Blue (default)
    ("Purple", Rgb(0xab, 0x47, 0xbc)),
    ("Pink", Rgb(0xf0, 0x62, 0x92)),
    ("Red", Rgb(0xe5, 0x39, 0x35)),
    ("Orange", Rgb(0xfb, 0x8c, 0x00)),
    ("Yellow", Rgb(0xfd, 0xd8, 0x35)),
    ("Green", Rgb(0x66, 0xbb, 0x6a)),
    ("Teal", Rgb(0x26, 0xa6, 0x9a)),
    ("Grey", Rgb(0x78, 0x90, 0x9c)),
];

pub fn icon_theme_installed(name: &str, xdg_data: &Path) -> bool {
    xdg_data.join("icons").join(name).join("index.theme").is_file()
        || Path::new("/usr/share/icons").join(name).join("index.theme").is_file()
}

/// Resolve nearest installed Colloid icon theme variant for `(polarity, seed_hex)`.
pub fn colloid_icon_theme(polarity: Polarity, seed_hex: &str, xdg_data: &Path) -> String {
    let suffix = match polarity {
        Polarity::Dark => "-Dark",
        Polarity::Light => "-Light",
    };
    let variant = match Rgb::from_hex(seed_hex) {
        Ok(rgb) => {
            let lab = lab_rgb(rgb);
            if lch_lab(lab).c < 0.045 {
                "Grey"
            } else {
                COLLOID_COLOURS
                    .iter()
                    .min_by(|a, b| lab_dist(lab, lab_rgb(a.1)).total_cmp(&lab_dist(lab, lab_rgb(b.1))))
                    .map(|(name, _)| *name)
                    .unwrap_or("")
            }
        }
        Err(_) => "",
    };

    let mut candidates = Vec::new();
    if variant.is_empty() {
        candidates.push(format!("Colloid{suffix}"));
        candidates.push("Colloid".to_string());
    } else {
        candidates.push(format!("Colloid-{variant}{suffix}"));
        candidates.push(format!("Colloid-{variant}"));
        candidates.push(format!("Colloid{suffix}"));
        candidates.push("Colloid".to_string());
    }
    for cand in &candidates {
        if icon_theme_installed(cand, xdg_data) {
            return cand.clone();
        }
    }
    candidates.into_iter().next().unwrap_or_else(|| "Colloid".to_string())
}

pub fn cursor_theme_for(polarity: Polarity) -> &'static str {
    match polarity {
        Polarity::Light => "Bibata-Modern-Classic",
        Polarity::Dark => "Bibata-Modern-Ice",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_substitution_handles_alpha_hex_and_errors_on_unknown() {
        let mut sem = BTreeMap::new();
        sem.insert("polarity".into(), "dark".into());
        sem.insert("accent".into(), "#7aa2f7".into());
        let mut glass = BTreeMap::new();
        glass.insert("WASHI_ALPHA".into(), "0.90".into());

        let vals = build_template_values(&sem, &glass);
        assert_eq!(vals["color_scheme"], "prefer-dark");
        assert_eq!(vals["WASHI_ALPHA_HEX"], "e6");

        let out = render_template("color=${accent} alpha=${WASHI_ALPHA_HEX} $raw", &vals, "test").unwrap();
        assert_eq!(out, "color=#7aa2f7 alpha=e6 $raw");

        assert!(render_template("${nonexistent}", &vals, "test").is_err());
    }

    #[test]
    fn manifest_parses_real_dotfiles_consumers_toml() {
        let path = Path::new("/home/devin/dotfiles/theme/.config/wallust/consumers.toml");
        if path.is_file() {
            let consumers = load_manifest(path).unwrap();
            assert!(consumers.len() >= 18);
        }
    }
}

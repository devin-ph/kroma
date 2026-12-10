//! Consumer output validators (`none`, `json`, `ini`, `toml`, `lua`, `css`, `kvantum`).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use regex::Regex;

use crate::color::{MIN_CONTRAST, Rgb, contrast};
use crate::manifest::ValidatorKind;

const KVANTUM_REQUIRED_IDS: [&str; 9] = [
    "button-normal",
    "button-focused",
    "button-pressed",
    "itemview-pressed",
    "itemview-toggled",
    "common-focused-top",
    "lineedit-normal",
    "header-separator",
    "arrow-down-normal",
];

pub fn validate_file(path: &Path, kind: ValidatorKind) -> Result<()> {
    let meta = fs::metadata(path)
        .with_context(|| format!("missing generated file {}", path.display()))?;
    if meta.len() == 0 {
        bail!("generated file is empty: {}", path.display());
    }
    let text = fs::read_to_string(path)
        .with_context(|| format!("cannot read generated file {}", path.display()))?;
    if text.contains("${") || text.contains("{{") {
        bail!("unexpanded template placeholder found in {}", path.display());
    }

    match kind {
        ValidatorKind::None => Ok(()),
        ValidatorKind::Json => {
            serde_json::from_str::<serde_json::Value>(&text)
                .with_context(|| format!("invalid JSON in {}", path.display()))?;
            Ok(())
        }
        ValidatorKind::Ini => {
            parse_ini(&text).with_context(|| format!("invalid INI in {}", path.display()))?;
            Ok(())
        }
        ValidatorKind::Toml => {
            let val: toml::Value = toml::from_str(&text)
                .with_context(|| format!("invalid TOML in {}", path.display()))?;
            if let Some(tbl) = val.as_table() {
                for obsolete in ["manager", "select"] {
                    if tbl.contains_key(obsolete) {
                        bail!("obsolete Yazi TOML section [{obsolete}] in {}", path.display());
                    }
                }
            }
            Ok(())
        }
        ValidatorKind::Lua => {
            let out = Command::new("luac")
                .arg("-p")
                .arg(path)
                .stdin(Stdio::null())
                .output()
                .context("failed to execute `luac -p`")?;
            if !out.status.success() {
                bail!(
                    "Lua syntax check failed for {}: {}",
                    path.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(())
        }
        ValidatorKind::Css => validate_css(&text, path),
        ValidatorKind::Kvantum => {
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if ext == "svg" {
                validate_kvantum_svg(&text, path)
            } else if ext == "kvconfig" {
                validate_kvantum_kvconfig(&text, path)
            } else {
                bail!("unexpected kvantum file extension: {}", path.display());
            }
        }
    }
}

fn validate_css(text: &str, path: &Path) -> Result<()> {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut depth: i32 = 0;
    while i < bytes.len() {
        // Strip /* ... */ comments
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        // Strip "..." or '...' strings
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'{' {
            depth += 1;
        } else if bytes[i] == b'}' {
            depth -= 1;
            if depth < 0 {
                bail!("unbalanced '}}' in CSS {}", path.display());
            }
        }
        i += 1;
    }
    if depth != 0 {
        bail!("unbalanced '{{' in CSS {}", path.display());
    }
    Ok(())
}

pub type IniSections = BTreeMap<String, BTreeMap<String, String>>;

pub fn parse_ini(text: &str) -> Result<IniSections> {
    let mut sections: IniSections = BTreeMap::new();
    let mut current: Option<String> = None;
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') && line.len() > 2 {
            let sec = line[1..line.len() - 1].trim().to_string();
            sections.entry(sec.clone()).or_default();
            current = Some(sec);
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            bail!("invalid INI line {}: {line:?}", idx + 1);
        };
        let Some(sec) = &current else {
            bail!("key outside [section] at line {}", idx + 1);
        };
        sections
            .entry(sec.clone())
            .or_default()
            .insert(k.trim().to_string(), v.trim().to_string());
    }
    Ok(sections)
}

fn parse_style(style: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for part in style.split(';') {
        if let Some((k, v)) = part.split_once(':') {
            out.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    out
}

fn is_valid_svg_color(v: &str) -> bool {
    if v == "none" || (v.starts_with("url(#") && v.ends_with(')')) {
        return true;
    }
    if let Some(hex) = v.strip_prefix('#') {
        return (hex.len() == 3 || hex.len() == 6) && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    false
}

fn validate_kvantum_svg(text: &str, path: &Path) -> Result<()> {
    let doc = roxmltree::Document::parse(text)
        .with_context(|| format!("invalid XML in {}", path.display()))?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" {
        bail!("expected <svg> root in {}", path.display());
    }

    let mut ids = HashSet::new();
    let url_re = Regex::new(r"url\(#([^)]+)\)").unwrap();
    let mut refs: Vec<String> = Vec::new();

    for node in doc.descendants().filter(|n| n.is_element()) {
        if let Some(id) = node.attribute("id")
            && !ids.insert(id.to_string())
        {
            bail!("duplicate SVG id {id:?} in {}", path.display());
        }
        for attr in node.attributes() {
            if attr.name().ends_with("href")
                && let Some(target) = attr.value().strip_prefix('#')
            {
                refs.push(target.to_string());
            }
        }
        if let Some(style) = node.attribute("style") {
            let props = parse_style(style);
            for key in ["fill", "stroke", "stop-color", "color"] {
                if let Some(val) = props.get(key) {
                    if !is_valid_svg_color(val) {
                        bail!("invalid SVG color {key}:{val} in {}", path.display());
                    }
                    for cap in url_re.captures_iter(val) {
                        refs.push(cap[1].to_string());
                    }
                }
            }
            for key in ["opacity", "fill-opacity", "stroke-opacity", "stop-opacity"] {
                if let Some(val) = props.get(key) {
                    let num: f64 = val
                        .parse()
                        .with_context(|| format!("invalid SVG opacity {key}:{val}"))?;
                    if !(0.0..=1.0).contains(&num) {
                        bail!("SVG opacity out of [0,1]: {key}:{val}");
                    }
                }
            }
        }
    }

    for req in KVANTUM_REQUIRED_IDS {
        if !ids.contains(req) {
            bail!("missing required Kvantum SVG id {req:?} in {}", path.display());
        }
    }
    for r in refs {
        if !ids.contains(&r) {
            bail!("unresolved SVG reference #{r} in {}", path.display());
        }
    }
    Ok(())
}

fn validate_kvantum_kvconfig(text: &str, path: &Path) -> Result<()> {
    let ini = parse_ini(text).with_context(|| format!("invalid kvconfig {}", path.display()))?;
    for (sec, keys) in &ini {
        for (k, v) in keys {
            if k.ends_with(".color") && v != "black" && Rgb::from_hex(v).is_err() {
                bail!("invalid color [{sec}] {k}={v:?} in {}", path.display());
            }
        }
    }
    Ok(())
}

/// Cross-file Kvantum semantic & WCAG validation (exact parity with `theme-update:validate_kvantum`).
pub fn validate_kvantum_pair(
    svg_path: &Path,
    kv_path: &Path,
    semantic: &BTreeMap<String, String>,
) -> Result<()> {
    let svg_text = fs::read_to_string(svg_path)?;
    let kv_text = fs::read_to_string(kv_path)?;
    let doc = roxmltree::Document::parse(&svg_text)?;
    let ini = parse_ini(&kv_text)?;

    let gen_colors = ini
        .get("GeneralColors")
        .context("kvconfig missing [GeneralColors]")?;
    const EXPECTED_GENERAL: [(&str, &str); 8] = [
        ("window.color", "background"),
        ("base.color", "surface"),
        ("alt.base.color", "surface_alt"),
        ("button.color", "surface_alt"),
        ("text.color", "foreground"),
        ("disabled.text.color", "foreground_muted"),
        ("highlight.color", "selection"),
        ("highlight.text.color", "on_selection"),
    ];
    for (kv_key, sem_key) in EXPECTED_GENERAL {
        let got = gen_colors.get(kv_key).map(String::as_str).unwrap_or("");
        let want = semantic.get(sem_key).map(String::as_str).unwrap_or("");
        if !got.eq_ignore_ascii_case(want) {
            bail!("[GeneralColors] {kv_key}={got:?} != {sem_key}={want:?}");
        }
    }

    // Check SVG fills on key elements.
    let mut node_styles: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for node in doc.descendants().filter(|n| n.is_element()) {
        if let Some(id) = node.attribute("id") {
            let mut props = node
                .attribute("style")
                .map(parse_style)
                .unwrap_or_default();
            if let Some(fill) = node.attribute("fill") {
                props.entry("fill".into()).or_insert_with(|| fill.to_string());
            }
            node_styles.insert(id.to_string(), props);
        }
    }
    let check_fill = |id: &str, sem_key: &str| -> Result<()> {
        let want = semantic.get(sem_key).map(String::as_str).unwrap_or("");
        let props = node_styles
            .get(id)
            .with_context(|| format!("missing SVG element #{id}"))?;
        let fill = props.get("fill").map(String::as_str).unwrap_or("");
        if !fill.eq_ignore_ascii_case(want) {
            bail!("SVG #{id} fill={fill:?} != {sem_key}={want:?}");
        }
        Ok(())
    };
    for id in ["button-normal", "path4928", "path4968", "button-focused", "path8668", "path8680"] {
        if node_styles.contains_key(id) {
            check_fill(id, "surface_alt")?;
        }
    }
    for id in ["itemview-pressed", "itemview-toggled"] {
        check_fill(id, "selection")?;
    }

    if let Some(iv) = ini.get("ItemView") {
        let on_sel = semantic.get("on_selection").map(String::as_str).unwrap_or("");
        for key in ["text.focus.color", "text.press.color", "text.toggle.color"] {
            if let Some(got) = iv.get(key)
                && !got.eq_ignore_ascii_case(on_sel)
            {
                bail!("[ItemView] {key}={got:?} != on_selection={on_sel:?}");
            }
        }
    }

    if let Some(general) = ini.get("%General") {
        for (k, want) in [
            ("composite", "true"),
            ("translucent_windows", "true"),
            ("reduce_window_opacity", "25"),
            ("blurring", "true"),
            ("popup_blurring", "true"),
        ] {
            let got = general.get(k).map(String::as_str).unwrap_or("");
            if got != want {
                bail!("[%General] {k}={got:?} != {want:?}");
            }
        }
    }
    if let Some(win) = ini.get("Window")
        && win.get("interior").map(String::as_str) != Some("false")
    {
        bail!("[Window] interior must be false");
    }

    let fg = Rgb::from_hex(&semantic["foreground"])?;
    let surf = Rgb::from_hex(&semantic["surface"])?;
    if contrast(fg, surf) < MIN_CONTRAST {
        bail!("Kvantum contrast foreground on surface < {MIN_CONTRAST}");
    }
    let on_sel = Rgb::from_hex(&semantic["on_selection"])?;
    let sel = Rgb::from_hex(&semantic["selection"])?;
    if contrast(on_sel, sel) < MIN_CONTRAST {
        bail!("Kvantum contrast on_selection on selection < {MIN_CONTRAST}");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn css_validator_handles_comments_strings_and_braces() {
        let td = TempDir::new().unwrap();
        let ok = td.path().join("ok.css");
        fs::write(&ok, "/* { unmatched in comment */ body { content: \"}\"; color: #fff; }\n").unwrap();
        assert!(validate_file(&ok, ValidatorKind::Css).is_ok());

        let bad = td.path().join("bad.css");
        fs::write(&bad, "body { color: #fff; ").unwrap();
        assert!(validate_file(&bad, ValidatorKind::Css).is_err());
    }

    #[test]
    fn universal_validator_rejects_unexpanded_tokens() {
        let td = TempDir::new().unwrap();
        let bad = td.path().join("bad.conf");
        fs::write(&bad, "color = ${accent}\n").unwrap();
        assert!(validate_file(&bad, ValidatorKind::None).is_err());
    }

    #[test]
    fn toml_validator_rejects_obsolete_yazi_sections() {
        let td = TempDir::new().unwrap();
        let bad = td.path().join("yazi.toml");
        fs::write(&bad, "[manager]\nfoo = 1\n").unwrap();
        assert!(validate_file(&bad, ValidatorKind::Toml).is_err());
    }
}

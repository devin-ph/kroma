//! Hardened root-owned SDDM login screen validator and atomic generation publisher for `kroma`.
//! Zero-Python Rust port of `wallust-sddm-sync` preserving every security boundary:
//! - `O_DIRECTORY | O_NOFOLLOW` on staging dir, owner UID + non-group/world-writable check
//! - `O_NOFOLLOW | O_NONBLOCK | O_NOCTTY` on staged files, `st_nlink == 1`, strict size caps
//! - Strict ASCII + SHA-256 checksum verification
//! - Exact 16-key `theme.conf` validation
//! - Structural JPEG marker walk without decoding (SOF0/1/2, 8-bit 1/3 components, 16..7680 x 16..4320)
//! - Atomic `gen-<hash[:16]>/` + `current` symlink + prune keeping `{current, previous}`.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Parser;
use sha2::{Digest, Sha256};
use tempfile::Builder as TempBuilder;

const MAX_CHECKSUM_BYTES: u64 = 1024;
const MAX_CONF_BYTES: u64 = 4096;
const MAX_BG_BYTES: u64 = 8 * 1024 * 1024;
const ROUNDS: usize = 5;

const ROLES: [&str; 11] = [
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

const SURFACE_KEYS: [&str; 4] = [
    "scrim_alpha",
    "washi_alpha",
    "veil_alpha",
    "grain_opacity",
];

#[derive(Parser)]
#[command(name = "kroma-sddm-sync", version)]
struct Args {
    #[arg(long)]
    source: PathBuf,
    #[arg(long)]
    dest: PathBuf,
    #[arg(long)]
    owner: u32,
}

fn read_staged_file(dir: &Path, name: &str, owner: u32, max_bytes: u64) -> Result<Vec<u8>> {
    let path = dir.join(name);
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(&path)
        .with_context(|| format!("cannot open staged file {name}"))?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("staged {name} is not a regular file");
    }
    if meta.uid() != owner {
        bail!("staged {name} owner {} != expected {owner}", meta.uid());
    }
    if meta.nlink() != 1 {
        bail!("staged {name} has nlink {} != 1", meta.nlink());
    }
    if meta.len() > max_bytes {
        bail!("staged {name} exceeds size limit ({} > {max_bytes})", meta.len());
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        bail!("staged {name} grew past limit during read");
    }
    Ok(buf)
}

fn parse_checksum(bytes: &[u8]) -> Result<(String, String)> {
    if !bytes.is_ascii() || !bytes.ends_with(b"\n") {
        bail!("checksum must be strict ASCII ending with newline");
    }
    let text = std::str::from_utf8(bytes)?;
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() != 2 {
        bail!("checksum must have exactly 2 lines");
    }
    let mut map = BTreeMap::new();
    for line in lines {
        let Some((hash, name)) = line.split_once("  ") else {
            bail!("malformed checksum line");
        };
        if hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            bail!("invalid sha256 hex in checksum");
        }
        if !matches!(name, "background.jpg" | "theme.conf") || map.contains_key(name) {
            bail!("unexpected or duplicate checksum target: {name}");
        }
        map.insert(name, hash.to_string());
    }
    Ok((
        map.remove("background.jpg").context("missing background.jpg checksum")?,
        map.remove("theme.conf").context("missing theme.conf checksum")?,
    ))
}

fn validate_theme_conf(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    if !bytes.is_ascii() || !bytes.ends_with(b"\n") {
        bail!("theme.conf must be strict ASCII ending with newline");
    }
    let text = std::str::from_utf8(bytes)?;
    let mut lines = text.lines();
    if lines.next() != Some("[General]") {
        bail!("theme.conf must start with [General]");
    }
    let mut map = BTreeMap::new();
    for line in lines {
        let Some((k, v)) = line.split_once('=') else {
            bail!("malformed theme.conf line: {line:?}");
        };
        if map.contains_key(k) {
            bail!("duplicate key in theme.conf: {k}");
        }
        map.insert(k.to_string(), v.to_string());
    }
    if map.len() != 1 + ROLES.len() + SURFACE_KEYS.len() {
        bail!("theme.conf must have exact 16 keys, got {}", map.len());
    }
    let polarity = map.get("polarity").map(String::as_str).unwrap_or("");
    if !matches!(polarity, "light" | "dark") {
        bail!("invalid polarity: {polarity:?}");
    }
    for role in ROLES {
        let val = map.get(role).with_context(|| format!("missing role {role}"))?;
        if val.len() != 7
            || !val.starts_with('#')
            || !val[1..].bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            bail!("invalid role hex {role}={val:?}");
        }
    }
    for key in SURFACE_KEYS {
        let val = map.get(key).with_context(|| format!("missing surface key {key}"))?;
        let parsed: f64 = val
            .parse()
            .with_context(|| format!("invalid surface float {key}={val:?}"))?;
        if !(0.0..=1.0).contains(&parsed) {
            bail!("surface value out of [0,1]: {key}={val}");
        }
    }
    Ok(map)
}

/// Structural JPEG walk without decoding pixel data (SOF0/1/2, 8-bit 1/3 components, 16..7680 x 16..4320).
fn validate_jpeg_structure(data: &[u8]) -> Result<()> {
    if data.len() < 4 || !data.starts_with(&[0xff, 0xd8, 0xff]) || !data.ends_with(&[0xff, 0xd9]) {
        bail!("invalid JPEG SOI/EOI markers");
    }
    let mut i = 2;
    let mut found_sof = false;
    while i < data.len() {
        if data[i] != 0xff {
            bail!("corrupt JPEG marker alignment at offset {i}");
        }
        while i < data.len() && data[i] == 0xff {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0xd9 {
            break; // EOI
        }
        if marker == 0xd8 || marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            continue;
        }
        if i + 2 > data.len() {
            bail!("truncated JPEG segment length");
        }
        let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > data.len() {
            bail!("invalid JPEG segment length {seg_len}");
        }
        if matches!(marker, 0xc0..=0xc2) {
            if seg_len < 8 {
                bail!("truncated JPEG SOF segment");
            }
            let precision = data[i + 2];
            let height = u16::from_be_bytes([data[i + 3], data[i + 4]]);
            let width = u16::from_be_bytes([data[i + 5], data[i + 6]]);
            let components = data[i + 7];
            if precision != 8 || !matches!(components, 1 | 3) {
                bail!("unsupported JPEG precision={precision} components={components}");
            }
            if !(16..=7680).contains(&width) || !(16..=4320).contains(&height) {
                bail!("JPEG dimensions out of bounds: {width}x{height}");
            }
            found_sof = true;
        }
        if marker == 0xda {
            // SOS: entropy-coded scan runs until EOI (already verified at end of buffer).
            break;
        }
        i += seg_len;
    }
    if !found_sof {
        bail!("JPEG missing SOF0/SOF1/SOF2 frame header");
    }
    Ok(())
}

fn sync_once(source: &Path, dest: &Path, owner: u32) -> Result<bool> {
    if !source.exists() {
        return Ok(false);
    }
    let dir_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(source)
        .with_context(|| format!("cannot open staging dir {}", source.display()))?;
    let dmeta = dir_file.metadata()?;
    if dmeta.uid() != owner {
        bail!("staging dir owner {} != expected {owner}", dmeta.uid());
    }
    if (dmeta.permissions().mode() & 0o022) != 0 {
        bail!("staging dir must not be group/world writable");
    }
    drop(dir_file);

    if !source.join("checksum").exists() {
        return Ok(false);
    }

    for _ in 0..ROUNDS {
        let sum_bytes = read_staged_file(source, "checksum", owner, MAX_CHECKSUM_BYTES)?;
        let (want_bg, want_conf) = parse_checksum(&sum_bytes)?;
        let bg_bytes = read_staged_file(source, "background.jpg", owner, MAX_BG_BYTES)?;
        let conf_bytes = read_staged_file(source, "theme.conf", owner, MAX_CONF_BYTES)?;

        let got_bg = hex::encode(Sha256::digest(&bg_bytes));
        let got_conf = hex::encode(Sha256::digest(&conf_bytes));
        if got_bg != want_bg || got_conf != want_conf {
            // Possibly restaged mid-read; retry if checksum changed.
            let sum_again = read_staged_file(source, "checksum", owner, MAX_CHECKSUM_BYTES)?;
            if sum_again != sum_bytes {
                continue;
            }
            bail!("SHA-256 mismatch in staged login screen");
        }

        let conf = validate_theme_conf(&conf_bytes)?;
        validate_jpeg_structure(&bg_bytes)?;

        fs::create_dir_all(dest)?;
        let gen_id = &hex::encode(Sha256::digest(&sum_bytes))[..16];
        let gen_name = format!("gen-{gen_id}");
        let gen_dir = dest.join(&gen_name);
        let current_link = dest.join("current");

        let prev_target = fs::read_link(&current_link)
            .ok()
            .and_then(|p| p.to_str().map(String::from));
        if prev_target.as_deref() == Some(gen_name.as_str()) && gen_dir.is_dir() {
            return Ok(false);
        }

        if !gen_dir.exists() {
            let tmp = TempBuilder::new().prefix(".gen-").tempdir_in(dest)?.keep();
            let bg_dest = tmp.join("background.jpg");
            fs::write(&bg_dest, &bg_bytes)?;
            let _ = fs::set_permissions(&bg_dest, fs::Permissions::from_mode(0o644));

            let wallpaper_path = gen_dir.join("background.jpg");
            let mut rendered = format!(
                "[General]\nwallpaper=\"{}\"\npolarity=\"{}\"\n",
                wallpaper_path.display(),
                conf["polarity"]
            );
            for role in ROLES {
                rendered.push_str(&format!("{role}=\"{}\"\n", conf[role]));
            }
            for key in SURFACE_KEYS {
                rendered.push_str(&format!("{key}=\"{}\"\n", conf[key]));
            }
            let conf_dest = tmp.join("theme.conf");
            fs::write(&conf_dest, rendered.as_bytes())?;
            let _ = fs::set_permissions(&conf_dest, fs::Permissions::from_mode(0o644));
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
            fs::rename(&tmp, &gen_dir)?;
        }

        let tmp_link = dest.join(format!(".current-{}", std::process::id()));
        let _ = fs::remove_file(&tmp_link);
        symlink(&gen_name, &tmp_link)?;
        fs::rename(&tmp_link, &current_link)?;

        // Prune old generations keeping {current, previous}.
        let mut keep = HashSet::new();
        keep.insert(gen_name);
        if let Some(prev) = prev_target {
            keep.insert(prev);
        }
        if let Ok(entries) = fs::read_dir(dest) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if (name.starts_with("gen-") || name.starts_with(".gen-") || name.starts_with(".current-"))
                    && !keep.contains(&name)
                {
                    let p = entry.path();
                    if p.is_dir() {
                        let _ = fs::remove_dir_all(p);
                    } else {
                        let _ = fs::remove_file(p);
                    }
                }
            }
        }
        return Ok(true);
    }
    bail!("staging changed too many times ({ROUNDS} rounds)")
}

fn main() -> Result<()> {
    let args = Args::parse();
    let published = sync_once(&args.source, &args.dest, args.owner)?;
    if published {
        println!("kroma-sddm-sync: published new login screen generation");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_jpeg() -> Vec<u8> {
        // Minimal valid SOI + SOF0 (64x64, 8-bit, 3 components) + SOS + EOI
        vec![
            0xff, 0xd8, // SOI
            0xff, 0xc0, 0x00, 0x11, // SOF0, len 17
            0x08, 0x00, 0x40, 0x00, 0x40, 0x03, // 8-bit, 64x64, 3 comp
            0x01, 0x11, 0x00, 0x02, 0x11, 0x00, 0x03, 0x11, 0x00,
            0xff, 0xda, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3f, 0x00, // SOS
            0xff, 0xd9, // EOI
        ]
    }

    fn sample_conf() -> String {
        "[General]\n\
         polarity=dark\n\
         background=#181715\n\
         surface=#252320\n\
         foreground=#e8e4dc\n\
         foreground_bright=#f5f2eb\n\
         foreground_muted=#a8a298\n\
         accent=#7aa2f7\n\
         accent_alt=#bb9af7\n\
         on_accent=#121316\n\
         border_active=#7dcfff\n\
         error=#f7768e\n\
         shadow=#0a0908\n\
         scrim_alpha=0.36\n\
         washi_alpha=0.90\n\
         veil_alpha=0.80\n\
         grain_opacity=0.028\n"
            .to_string()
    }

    #[test]
    fn valid_staging_publishes_generation_and_rejects_bad_checksum() {
        let td = TempDir::new().unwrap();
        let src = td.path().join("staging");
        let dst = td.path().join("dest");
        fs::create_dir(&src).unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o700)).unwrap();

        let uid = unsafe { libc::getuid() };
        let jpg = sample_jpeg();
        let conf = sample_conf();
        let sum = format!(
            "{}  background.jpg\n{}  theme.conf\n",
            hex::encode(Sha256::digest(&jpg)),
            hex::encode(Sha256::digest(conf.as_bytes()))
        );
        fs::write(src.join("background.jpg"), &jpg).unwrap();
        fs::write(src.join("theme.conf"), &conf).unwrap();
        fs::write(src.join("checksum"), &sum).unwrap();

        assert!(sync_once(&src, &dst, uid).unwrap());
        assert!(dst.join("current/theme.conf").is_file());
        assert!(dst.join("current/background.jpg").is_file());

        // Second identical run is a no-op.
        assert!(!sync_once(&src, &dst, uid).unwrap());

        // Corrupt checksum is rejected.
        fs::write(src.join("checksum"), "0".repeat(64) + "  background.jpg\n" + &"0".repeat(64) + "  theme.conf\n").unwrap();
        assert!(sync_once(&src, &dst, uid).is_err());

        // Group-writable staging dir is rejected.
        fs::set_permissions(&src, fs::Permissions::from_mode(0o770)).unwrap();
        assert!(sync_once(&src, &dst, uid).is_err());
    }
}

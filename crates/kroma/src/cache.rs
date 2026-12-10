//! Unified thumbnail & palette cache with adaptive CPU/I/O/battery throttling and orphan pruning.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use fast_image_resize::images::{Image as FirImage, ImageRef as FirImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::codecs::jpeg::JpegEncoder;
use image::RgbImage;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::Builder as TempBuilder;

use crate::color::Polarity;
use crate::palette::{cover_resize_rgb, open_rgb_oriented, thumbnail_metadata};

pub const THUMB_W: u32 = 320;
pub const THUMB_H: u32 = 180;
pub const INDEX_VERSION: u32 = 1;
pub const PALETTE_CACHE_VERSION: u32 = 1;
pub const COLOURS_COUNT: usize = 6;
pub const STALE_TMP_SECS: u64 = 600;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexFile {
    pub version: u32,
    pub items: BTreeMap<String, IndexEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexEntry {
    pub size: u64,
    pub mtime: i64,
    #[serde(default)]
    pub added: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub colours: Option<Vec<(String, f64)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub polarity: Option<Polarity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brightness: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swatches: Option<Vec<String>>,
}

impl IndexEntry {
    pub fn matches(&self, size: u64, mtime: i64) -> bool {
        self.size == size && self.mtime == mtime
    }

    pub fn has_metadata(&self) -> bool {
        self.colours.is_some() && self.polarity.is_some() && self.swatches.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThumbInfo {
    pub colours: Vec<(String, f64)>,
    pub polarity: Polarity,
    pub brightness: f64,
    pub swatches: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedPalette {
    pub semantic: String,
    pub glass: String,
}

/// Ensure directory exists with mode `0700` (non-symlink).
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("failed to create {}", path.display()))?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    Ok(())
}

/// Detect whether the machine is currently discharging on battery power (Linux sysfs).
pub fn is_on_battery() -> bool {
    let Ok(entries) = fs::read_dir("/sys/class/power_supply") else {
        return false;
    };
    let mut saw_discharging = false;
    for entry in entries.flatten() {
        let dir = entry.path();
        let kind = fs::read_to_string(dir.join("type")).unwrap_or_default();
        match kind.trim() {
            "Mains" => {
                if fs::read_to_string(dir.join("online")).unwrap_or_default().trim() == "1" {
                    return false;
                }
            }
            "Battery"
                if fs::read_to_string(dir.join("status"))
                    .unwrap_or_default()
                    .trim()
                    == "Discharging" =>
            {
                saw_discharging = true;
            }
            _ => {}
        }
    }
    saw_discharging
}

/// Compute adaptive worker thread count across low-end laptops and high-end desktops.
pub fn effective_workers(config_max: usize, cli_jobs: Option<usize>, battery_aware: bool) -> usize {
    if let Some(j) = cli_jobs {
        return j.max(1);
    }
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
    let base = if config_max > 0 {
        config_max
    } else {
        (cpus / 2).clamp(1, 4)
    };
    if battery_aware && is_on_battery() {
        1
    } else {
        base.max(1)
    }
}

/// Lower CPU (`nice 19`) and Linux I/O (`IOPRIO_CLASS_IDLE`) priority for background syncs.
pub fn lower_process_priority() {
    // SAFETY: `nice` and `syscall(SYS_ioprio_set, ...)` are standard Linux process priority calls.
    unsafe {
        let _ = libc::nice(19);
        #[cfg(target_os = "linux")]
        {
            const IOPRIO_WHO_PROCESS: libc::c_int = 1;
            const IOPRIO_CLASS_IDLE: libc::c_int = 3;
            const IOPRIO_CLASS_SHIFT: libc::c_int = 13;
            let _ = libc::syscall(
                libc::SYS_ioprio_set,
                IOPRIO_WHO_PROCESS,
                0 as libc::c_int,
                IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT,
            );
        }
    }
}

// -- index locking & persistence ------------------------------------------------------------

pub fn with_index_lock<T, F>(thumbs_dir: &Path, f: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    ensure_private_dir(thumbs_dir)?;
    let lock_path = thumbs_dir.join("index.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .with_context(|| format!("failed to open {}", lock_path.display()))?;

    // SAFETY: `file` holds a valid open file descriptor until end of scope.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("failed to lock index.lock");
    }
    let out = f();
    drop(file);
    out
}

pub fn load_index(thumbs_dir: &Path) -> BTreeMap<String, IndexEntry> {
    let path = thumbs_dir.join("index.json");
    let Ok(text) = fs::read_to_string(&path) else {
        return BTreeMap::new();
    };
    match serde_json::from_str::<IndexFile>(&text) {
        Ok(file) if file.version == INDEX_VERSION => file.items,
        _ => BTreeMap::new(),
    }
}

pub fn save_index(thumbs_dir: &Path, items: &BTreeMap<String, IndexEntry>) -> Result<()> {
    ensure_private_dir(thumbs_dir)?;
    let payload = serde_json::to_vec(&IndexFile {
        version: INDEX_VERSION,
        items: items.clone(),
    })?;
    atomic_write(thumbs_dir, ".index-", ".json", &thumbs_dir.join("index.json"), &payload, 0o600)
}

pub fn atomic_write(
    dir: &Path,
    prefix: &str,
    suffix: &str,
    target: &Path,
    bytes: &[u8],
    mode: u32,
) -> Result<()> {
    let mut tmp = TempBuilder::new()
        .prefix(prefix)
        .suffix(suffix)
        .tempfile_in(dir)
        .with_context(|| format!("failed to create temp file in {}", dir.display()))?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all().ok();
    let _ = fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mode));
    tmp.persist(target)
        .map_err(|e| e.error)
        .with_context(|| format!("failed to atomically replace {}", target.display()))?;
    Ok(())
}

// -- thumbnail cache ------------------------------------------------------------------------

pub fn thumb_size_dir(thumbs_dir: &Path) -> PathBuf {
    thumbs_dir.join(format!("{THUMB_W}x{THUMB_H}"))
}

pub fn thumb_path(thumbs_dir: &Path, wallpaper_path: &Path, size: u64, mtime: i64) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(wallpaper_path.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");
    hasher.update(size.to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(mtime.to_string().as_bytes());
    let key = &hex::encode(hasher.finalize())[..40];
    thumb_size_dir(thumbs_dir).join(format!("{key}.jpg"))
}

/// Fast median-cut colour extraction matching `wallpaper-library`'s 6-colour `[hex, share]` output.
pub fn colours_from_rgb(img: &RgbImage) -> Vec<(String, f64)> {
    // Downsample to 64x36 with Box filter (same as Pillow's Image.Resampling.BOX).
    let (w, h) = img.dimensions();
    let small_pixels: Vec<[u8; 3]> = if let Ok(src) = FirImageRef::new(w, h, img.as_raw(), PixelType::U8x3) {
        let mut dst = FirImage::new(64, 36, PixelType::U8x3);
        let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Box));
        let mut resizer = Resizer::new();
        if resizer.resize(&src, &mut dst, Some(&opts)).is_ok() {
            dst.into_vec()
                .as_chunks::<3>()
                .0
                .to_vec()
        } else {
            img.pixels().map(|p| p.0).collect()
        }
    } else {
        img.pixels().map(|p| p.0).collect()
    };

    if small_pixels.is_empty() {
        return Vec::new();
    }
    let total = small_pixels.len() as f64;
    let mut boxes: Vec<Vec<[u8; 3]>> = vec![small_pixels];

    while boxes.len() < COLOURS_COUNT {
        // Pick box with largest channel range (tie-break by pixel count).
        let Some((idx, split_ch)) = boxes
            .iter()
            .enumerate()
            .filter(|(_, b)| b.len() > 1)
            .map(|(i, b)| {
                let mut mins = [255u8; 3];
                let mut maxs = [0u8; 3];
                for p in b {
                    for c in 0..3 {
                        mins[c] = mins[c].min(p[c]);
                        maxs[c] = maxs[c].max(p[c]);
                    }
                }
                let ranges = [maxs[0] - mins[0], maxs[1] - mins[1], maxs[2] - mins[2]];
                let (ch, &max_r) = ranges.iter().enumerate().max_by_key(|&(_, r)| r).unwrap();
                (i, ch, max_r, b.len())
            })
            .filter(|&(_, _, r, _)| r > 0)
            .max_by_key(|&(_, _, r, len)| (r as usize * len, len))
            .map(|(i, ch, _, _)| (i, ch))
        else {
            break;
        };

        let mut bucket = boxes.swap_remove(idx);
        bucket.sort_unstable_by_key(|p| p[split_ch]);
        let mid = bucket.len() / 2;
        let right = bucket.split_off(mid);
        boxes.push(bucket);
        boxes.push(right);
    }

    let mut out: Vec<(String, f64, usize)> = boxes
        .into_iter()
        .filter(|b| !b.is_empty())
        .map(|b| {
            let len = b.len();
            let (mut sr, mut sg, mut sb) = (0u64, 0u64, 0u64);
            for p in &b {
                sr += u64::from(p[0]);
                sg += u64::from(p[1]);
                sb += u64::from(p[2]);
            }
            let r = (sr as f64 / len as f64).round_ties_even().clamp(0.0, 255.0) as u8;
            let g = (sg as f64 / len as f64).round_ties_even().clamp(0.0, 255.0) as u8;
            let bl = (sb as f64 / len as f64).round_ties_even().clamp(0.0, 255.0) as u8;
            let share = ((len as f64 / total) * 1000.0).round_ties_even() / 1000.0;
            (format!("#{r:02x}{g:02x}{bl:02x}"), share, len)
        })
        .collect();
    out.sort_by_key(|a| std::cmp::Reverse(a.2));
    out.into_iter().map(|(hex, share, _)| (hex, share)).collect()
}

pub fn thumb_info_from_rgb(img: &RgbImage) -> Result<ThumbInfo> {
    let colours = colours_from_rgb(img);
    let meta = thumbnail_metadata(img)?;
    Ok(ThumbInfo {
        colours,
        polarity: meta.polarity,
        brightness: meta.brightness,
        swatches: meta.swatches,
    })
}

/// Create thumbnail atomically unless it already exists; returns `(ThumbInfo, was_newly_made)`.
pub fn make_thumbnail(source: &Path, target: &Path) -> Result<(ThumbInfo, bool)> {
    if target.is_file() {
        let existing = open_rgb_oriented(target)?;
        return Ok((thumb_info_from_rgb(&existing)?, false));
    }
    let img = open_rgb_oriented(source)?;
    let thumb = cover_resize_rgb(&img, THUMB_W, THUMB_H)?;
    let mut jpg_bytes = Vec::with_capacity(24 * 1024);
    let mut encoder = JpegEncoder::new_with_quality(&mut jpg_bytes, 84);
    encoder.encode_image(&thumb)?;
    let parent = target.parent().context("thumbnail target has no parent")?;
    ensure_private_dir(parent)?;
    atomic_write(parent, ".thumb-", ".jpg", target, &jpg_bytes, 0o600)?;
    let info = thumb_info_from_rgb(&thumb)?;
    Ok((info, true))
}

pub fn prune_thumbnails(thumbs_dir: &Path, keep_names: &HashSet<String>) -> usize {
    let dir = thumb_size_dir(thumbs_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    let cutoff = SystemTime::now().checked_sub(Duration::from_secs(STALE_TMP_SECS));
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if keep_names.contains(name_str.as_ref()) {
            continue;
        }
        let is_tmp = name_str.starts_with(".thumb-");
        let is_jpg = name_str.ends_with(".jpg");
        if !is_tmp && !is_jpg {
            continue;
        }
        let Ok(meta) = entry.path().symlink_metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        if is_tmp
            && let (Some(cut), Ok(mtime)) = (cutoff, meta.modified())
            && mtime > cut
        {
            continue;
        }
        if fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

// -- palette cache --------------------------------------------------------------------------

pub fn policy_content_hash(policy_path: &Path) -> String {
    let mut hasher = Sha256::new();
    match fs::read(policy_path) {
        Ok(bytes) => hasher.update(&bytes),
        Err(_) => hasher.update(b"default"),
    }
    hex::encode(hasher.finalize())[..16].to_string()
}

pub fn palette_cache_key(wallpaper: &Path, policy_hash: &str) -> Result<String> {
    let real = fs::canonicalize(wallpaper)
        .with_context(|| format!("cannot canonicalize {}", wallpaper.display()))?;
    let meta = fs::metadata(&real)
        .with_context(|| format!("cannot stat {}", real.display()))?;
    let mtime_ns = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
    let mut hasher = Sha256::new();
    hasher.update(format!("kroma-v{PALETTE_CACHE_VERSION}").as_bytes());
    hasher.update(b"\0");
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update(b"\0");
    hasher.update(real.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");
    hasher.update(meta.len().to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(mtime_ns.to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(policy_hash.as_bytes());
    Ok(hex::encode(hasher.finalize())[..40].to_string())
}

pub fn load_palette_cache(cache_dir: &Path, key: &str) -> Option<CachedPalette> {
    let path = cache_dir.join(format!("{key}.json"));
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str::<CachedPalette>(&text).ok()
}

pub fn save_palette_cache(cache_dir: &Path, key: &str, semantic: &str, glass: &str) -> Result<()> {
    ensure_private_dir(cache_dir)?;
    let bytes = serde_json::to_vec(&CachedPalette {
        semantic: semantic.to_string(),
        glass: glass.to_string(),
    })?;
    atomic_write(
        cache_dir,
        ".pcache-",
        ".json",
        &cache_dir.join(format!("{key}.json")),
        &bytes,
        0o600,
    )
}

pub fn prune_palette_cache(cache_dir: &Path, keep_names: &HashSet<String>) -> usize {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return 0;
    };
    let cutoff = SystemTime::now().checked_sub(Duration::from_secs(STALE_TMP_SECS));
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if keep_names.contains(name_str.as_ref()) {
            continue;
        }
        let is_tmp = name_str.starts_with(".pcache-");
        let is_json = name_str.ends_with(".json");
        if !is_tmp && !is_json {
            continue;
        }
        let Ok(meta) = entry.path().symlink_metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        if is_tmp
            && let (Some(cut), Ok(mtime)) = (cutoff, meta.modified())
            && mtime > cut
        {
            continue;
        }
        if fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Remove a single file quietly (used for immediate cache eviction on trash).
pub fn remove_file_quiet(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Open a regular file safely with `O_NOFOLLOW` and check `is_file()`.
pub fn open_regular_nofollow(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    if !file.metadata()?.is_file() {
        anyhow::bail!("not a regular file: {}", path.display());
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn palette_cache_roundtrip_and_orphan_prune() {
        let td = TempDir::new().unwrap();
        let cache = td.path().join("palette-cache");
        save_palette_cache(&cache, "aaa", "polarity=\"dark\"\n", "WASHI_ALPHA=0.90\n").unwrap();
        save_palette_cache(&cache, "bbb", "polarity=\"light\"\n", "WASHI_ALPHA=0.84\n").unwrap();

        let loaded = load_palette_cache(&cache, "aaa").unwrap();
        assert_eq!(loaded.semantic, "polarity=\"dark\"\n");
        assert_eq!(loaded.glass, "WASHI_ALPHA=0.90\n");

        let keep: HashSet<String> = ["aaa.json".to_string()].into_iter().collect();
        let removed = prune_palette_cache(&cache, &keep);
        assert_eq!(removed, 1);
        assert!(cache.join("aaa.json").is_file());
        assert!(!cache.join("bbb.json").is_file());
    }

    #[test]
    fn thumbnail_make_and_prune_works() {
        let td = TempDir::new().unwrap();
        let wp = td.path().join("test.png");
        let img = RgbImage::from_fn(400, 300, |x, _| {
            if x < 200 { image::Rgb([30, 50, 90]) } else { image::Rgb([180, 90, 60]) }
        });
        img.save(&wp).unwrap();

        let thumbs = td.path().join("thumbs");
        let target = thumb_path(&thumbs, &wp, 1234, 5678);
        let (info, made) = make_thumbnail(&wp, &target).unwrap();
        assert!(made);
        assert!(target.is_file());
        assert!(!info.colours.is_empty());
        assert!(info.swatches.len() >= 4);

        // Second call hits existing thumbnail.
        let (_, made2) = make_thumbnail(&wp, &target).unwrap();
        assert!(!made2);

        // Prune removes unreferenced thumbnails.
        let orphan = thumb_size_dir(&thumbs).join("deadbeef.jpg");
        fs::write(&orphan, b"stale").unwrap();
        let keep: HashSet<String> = [target.file_name().unwrap().to_string_lossy().into_owned()]
            .into_iter()
            .collect();
        assert_eq!(prune_thumbnails(&thumbs, &keep), 1);
        assert!(target.is_file());
        assert!(!orphan.exists());
    }

    #[test]
    fn effective_workers_respects_override() {
        assert_eq!(effective_workers(0, Some(3), true), 3);
        assert!(effective_workers(0, None, false) >= 1);
    }
}

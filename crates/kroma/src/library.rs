//! Safe wallpaper discovery, listing, preview, trash, and unified thumbnail + palette sync.
//! Replaces `wallpaper-library` with native Rust speed and two-tier cache synchronization.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use image::{ImageFormat, ImageReader};
use rayon::ThreadPoolBuilder;
use serde::Serialize;

use crate::cache::{
    IndexEntry, ThumbInfo, ensure_private_dir, is_on_battery, load_index, load_palette_cache,
    lower_process_priority, make_thumbnail, open_regular_nofollow, palette_cache_key,
    policy_content_hash, prune_palette_cache, prune_thumbnails, remove_file_quiet, save_index,
    save_palette_cache, thumb_path, thumb_size_dir, with_index_lock,
};
use crate::color::Polarity;
use crate::config::{KromaConfig, ResolvedPaths};
use crate::glass::{compute_glass, format_glass_env};
use crate::palette::{format_semantic_env, interpret_wallpaper, parse_env_str};

const EXTENSIONS: [&str; 4] = ["jpg", "jpeg", "png", "webp"];
const BATCH_GAP_NS: i64 = 300 * 1_000_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileWitness {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
}

fn witness(path: &Path) -> Result<FileWitness> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("cannot lstat {}", path.display()))?;
    Ok(FileWitness {
        dev: meta.dev(),
        ino: meta.ino(),
        size: meta.len(),
        mtime_ns: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
        ctime_ns: meta.ctime() * 1_000_000_000 + meta.ctime_nsec(),
    })
}

fn no_links(path: &Path) -> Result<()> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if let Ok(meta) = fs::symlink_metadata(p)
            && meta.file_type().is_symlink()
        {
            bail!("Symlink boundary refused: {}", path.display());
        }
        cur = p.parent();
    }
    Ok(())
}

/// Verify a wallpaper is a complete, supported regular image whose bytes did not change mid-check.
pub fn eligible(path: &Path, full: bool) -> Result<FileWitness> {
    let real = fs::canonicalize(path)
        .with_context(|| format!("cannot resolve {}", path.display()))?;
    let before = witness(&real)?;
    if before.size == 0 {
        bail!("empty image");
    }
    let mut file = open_regular_nofollow(&real)?;
    let mut header = [0u8; 12];
    let header_len = file.read(&mut header)?;

    let tail_start = before.size.saturating_sub(65_536);
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;

    let reader = ImageReader::open(&real)?
        .with_guessed_format()
        .context("unsupported image format")?;
    let fmt = reader.format().context("unsupported image format")?;
    let (w, h) = reader.into_dimensions().context("cannot read image dimensions")?;
    if w < 1 || h < 1 {
        bail!("unsupported image dimensions");
    }

    match fmt {
        ImageFormat::Jpeg => {
            if !tail.windows(2).any(|w| w == [0xff, 0xd9]) {
                bail!("unfinished JPEG");
            }
        }
        ImageFormat::Png => {
            const IEND: &[u8] = b"\x00\x00\x00\x00IEND\xaeB`\x82";
            if !tail.windows(IEND.len()).any(|w| w == IEND) {
                bail!("unfinished PNG");
            }
        }
        ImageFormat::WebP => {
            if header_len < 12 {
                bail!("unfinished WebP");
            }
            let riff_len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as u64;
            if riff_len + 8 > before.size {
                bail!("unfinished WebP");
            }
        }
        _ => {}
    }

    if full {
        let _ = crate::palette::open_rgb_oriented(&real)?;
    }
    if witness(&real)? != before {
        bail!("image changed during validation");
    }
    Ok(before)
}

#[derive(Debug, Clone, Copy)]
struct ScannedFile {
    size: u64,
    mtime_ns: i64,
    added_ns: i64,
}

fn scan(root: &Path) -> Result<(BTreeMap<String, ScannedFile>, Vec<String>)> {
    no_links(root)?;
    let mut found = BTreeMap::new();
    let mut errors = Vec::new();

    if !root.is_dir() {
        errors.push("Managed root unavailable".to_string());
        return Ok((found, errors));
    }

    fn visit(
        root: &Path,
        folder: &Path,
        found: &mut BTreeMap<String, ScannedFile>,
        errors: &mut Vec<String>,
    ) {
        let entries = match fs::read_dir(folder) {
            Ok(it) => it,
            Err(e) => {
                errors.push(format!("'{}': {e}", folder.display()));
                return;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(lmeta) = fs::symlink_metadata(&path) else { continue };
            if lmeta.is_dir() {
                // Do not descend into symlinked directories.
                visit(root, &path, found, errors);
                continue;
            }
            let ext_ok = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()));
            if !ext_ok {
                continue;
            }
            // Follow symlinks for image files (dotfiles link sample wallpapers into the library).
            let Ok(meta) = fs::metadata(&path) else { continue };
            if !meta.is_file() {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let mtime_ns = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
            let added_ns = lmeta.ctime() * 1_000_000_000 + lmeta.ctime_nsec();
            found.insert(
                rel,
                ScannedFile {
                    size: meta.len(),
                    mtime_ns,
                    added_ns,
                },
            );
        }
    }

    visit(root, root, &mut found, &mut errors);
    Ok((found, errors))
}

pub fn discover(root: &Path, thumbs_dir: &Path) -> Result<(BTreeMap<String, IndexEntry>, Vec<String>)> {
    let (found, mut errors) = scan(root)?;
    let mut gone: Vec<(String, IndexEntry)> = Vec::new();

    let entries = with_index_lock(thumbs_dir, || {
        let known = load_index(thumbs_dir);
        let mut entries = BTreeMap::new();
        let mut dirty = false;

        for (name, sf) in &found {
            let mut entry = if let Some(prev) = known.get(name)
                && prev.matches(sf.size, sf.mtime_ns)
            {
                prev.clone()
            } else {
                dirty = true;
                let mut fresh = IndexEntry {
                    size: sf.size,
                    mtime: sf.mtime_ns,
                    added: sf.added_ns,
                    error: None,
                    colours: None,
                    polarity: None,
                    brightness: None,
                    swatches: None,
                };
                match eligible(&root.join(name), false) {
                    Ok(w) => {
                        fresh.size = w.size;
                        fresh.mtime = w.mtime_ns;
                    }
                    Err(e) => {
                        fresh.error = Some(e.to_string());
                    }
                }
                fresh
            };

            if entry.added != sf.added_ns {
                entry.added = sf.added_ns;
                dirty = true;
            }
            entries.insert(name.clone(), entry);
        }

        for (name, old) in &known {
            let still_same = entries
                .get(name)
                .is_some_and(|cur| cur.matches(old.size, old.mtime));
            if !still_same {
                gone.push((name.clone(), old.clone()));
                dirty = true;
            }
        }

        if dirty {
            save_index(thumbs_dir, &entries)?;
        }
        Ok(entries)
    })?;

    for (name, old) in gone {
        if old.error.is_none() {
            remove_file_quiet(&thumb_path(thumbs_dir, &root.join(&name), old.size, old.mtime));
        }
    }

    for (name, entry) in &entries {
        if let Some(err) = &entry.error {
            errors.push(format!("'{}': {err}", root.join(name).display()));
        }
    }

    Ok((entries, errors))
}

/// Valid wallpapers ordered newest batch first (`BATCH_GAP_NS`), alphabetically within each batch.
pub fn ordered_wallpapers(entries: &BTreeMap<String, IndexEntry>) -> Vec<String> {
    let mut names: Vec<String> = entries
        .iter()
        .filter(|(_, e)| e.error.is_none())
        .map(|(n, _)| n.clone())
        .collect();
    names.sort_by(|a, b| entries[b].added.cmp(&entries[a].added).then_with(|| a.cmp(b)));

    let mut batch: usize = 0;
    let mut last: Option<i64> = None;
    let mut batches: HashMap<String, usize> = HashMap::with_capacity(names.len());
    for name in &names {
        let added = entries[name].added;
        if let Some(prev) = last
            && prev - added > BATCH_GAP_NS
        {
            batch += 1;
        }
        batches.insert(name.clone(), batch);
        last = Some(added);
    }

    names.sort_by(|a, b| batches[a].cmp(&batches[b]).then_with(|| a.cmp(b)));
    names
}

pub fn current_wallpaper(state_dir: &Path) -> Option<String> {
    let path = state_dir.join("current-wallpaper");
    let text = fs::read_to_string(path).ok()?;
    let trimmed = text.trim_end_matches('\n');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[derive(Debug, Serialize)]
pub struct ListItem {
    pub name: String,
    pub path: String,
    pub thumbnail: String,
    pub ready: bool,
    pub colours: Option<Vec<(String, f64)>>,
    pub polarity: Option<Polarity>,
    pub brightness: Option<f64>,
    pub swatches: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
pub struct ListResult {
    pub errors: Vec<String>,
    pub root: String,
    pub current: Option<String>,
    pub items: Vec<ListItem>,
}

pub fn list_library(root: &Path, thumbs_dir: &Path, state_dir: &Path) -> Result<ListResult> {
    let (entries, errors) = discover(root, thumbs_dir)?;
    let mut items = Vec::new();
    for name in ordered_wallpapers(&entries) {
        let path = root.join(&name);
        let entry = &entries[&name];
        let thumb = thumb_path(thumbs_dir, &path, entry.size, entry.mtime);
        let display_path = if fs::symlink_metadata(&path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            fs::canonicalize(&path).unwrap_or_else(|_| path.clone())
        } else {
            path
        };
        items.push(ListItem {
            name,
            path: display_path.to_string_lossy().into_owned(),
            thumbnail: thumb.to_string_lossy().into_owned(),
            ready: thumb.is_file(),
            colours: entry.colours.clone(),
            polarity: entry.polarity,
            brightness: entry.brightness,
            swatches: entry.swatches.clone(),
        });
    }
    Ok(ListResult {
        errors,
        root: root.to_string_lossy().into_owned(),
        current: current_wallpaper(state_dir),
        items,
    })
}

fn record_metadata(
    thumbs_dir: &Path,
    snapshot: &BTreeMap<String, IndexEntry>,
    found: &HashMap<String, ThumbInfo>,
) -> Result<()> {
    if found.is_empty() {
        return Ok(());
    }
    with_index_lock(thumbs_dir, || {
        let mut index = load_index(thumbs_dir);
        for (name, info) in found {
            if let (Some(orig), Some(cur)) = (snapshot.get(name), index.get_mut(name))
                && cur.matches(orig.size, orig.mtime)
            {
                cur.colours = Some(info.colours.clone());
                cur.polarity = Some(info.polarity);
                cur.brightness = Some(info.brightness);
                cur.swatches = Some(info.swatches.clone());
            }
        }
        save_index(thumbs_dir, &index)
    })
}

#[derive(Debug, Clone)]
pub struct SyncOptions {
    pub progress: bool,
    pub include_palettes: bool,
    pub jobs: Option<usize>,
    pub background: bool,
    pub skip_on_battery: bool,
    pub debounce_secs: u64,
}

#[derive(Debug, Serialize)]
pub struct SyncResult {
    pub complete: bool,
    pub done: bool,
    pub wallpapers: usize,
    pub made: usize,
    pub removed: usize,
    pub palettes_warmed: usize,
    pub palettes_pruned: usize,
    pub skipped_palettes_battery: bool,
    pub failed: Vec<String>,
    pub errors: Vec<String>,
}

/// Synchronize thumbnail cache and (optionally) palette cache with adaptive throttling & orphan pruning.
pub fn sync_caches(
    root: &Path,
    paths: &ResolvedPaths,
    config: &KromaConfig,
    opts: &SyncOptions,
) -> Result<SyncResult> {
    if opts.debounce_secs > 0 {
        std::thread::sleep(Duration::from_secs(opts.debounce_secs));
    }
    if opts.background {
        lower_process_priority();
    }

    let (entries, errors) = discover(root, &paths.thumbs_dir)?;
    ensure_private_dir(&thumb_size_dir(&paths.thumbs_dir))?;
    let ordered = ordered_wallpapers(&entries);

    let wanted_thumbs: HashMap<String, PathBuf> = ordered
        .iter()
        .map(|name| {
            let e = &entries[name];
            (name.clone(), thumb_path(&paths.thumbs_dir, &root.join(name), e.size, e.mtime))
        })
        .collect();

    let missing_thumbs: Vec<String> = ordered
        .iter()
        .filter(|name| {
            let target = &wanted_thumbs[*name];
            !target.is_file() || !entries[*name].has_metadata()
        })
        .cloned()
        .collect();

    let workers = crate::cache::effective_workers(
        config.cache.max_workers,
        opts.jobs,
        config.cache.battery_aware,
    );
    let pool = ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .context("failed to build rayon thread pool")?;

    let mut made = 0usize;
    let failed: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let pending: Mutex<HashMap<String, ThumbInfo>> = Mutex::new(HashMap::new());
    let made_count: Mutex<usize> = Mutex::new(0);

    if !missing_thumbs.is_empty() {
        use rayon::prelude::*;
        let thumbs_dir = &paths.thumbs_dir;
        pool.install(|| {
            missing_thumbs.par_iter().for_each(|name| {
                let src = root.join(name);
                let target = &wanted_thumbs[name];
                match make_thumbnail(&src, target) {
                    Ok((info, newly_made)) => {
                        if newly_made {
                            *made_count.lock().unwrap() += 1;
                        }
                        if opts.progress {
                            let payload = serde_json::json!({
                                "path": src.to_string_lossy(),
                                "thumbnail": target.to_string_lossy(),
                                "colours": info.colours,
                                "polarity": info.polarity,
                                "brightness": info.brightness,
                                "swatches": info.swatches,
                            });
                            println!("{payload}");
                        }
                        let mut guard = pending.lock().unwrap();
                        guard.insert(name.clone(), info);
                        if guard.len() >= 64 {
                            let batch = std::mem::take(&mut *guard);
                            drop(guard);
                            let _ = record_metadata(thumbs_dir, &entries, &batch);
                        }
                    }
                    Err(err) => {
                        failed.lock().unwrap().push(format!("'{name}': {err}"));
                    }
                }
            });
        });
        let rest = pending.into_inner().unwrap();
        let _ = record_metadata(&paths.thumbs_dir, &entries, &rest);
        made = made_count.into_inner().unwrap();
    }

    // Pre-warm palette cache if requested.
    let mut palettes_warmed = 0usize;
    let mut palettes_pruned = 0usize;
    let mut skipped_palettes_battery = false;

    if opts.include_palettes {
        ensure_private_dir(&paths.palette_cache_dir)?;
        let policy_hash = policy_content_hash(&paths.glass_policy);
        let policy_text = fs::read_to_string(&paths.glass_policy).ok();

        let mut keep_palettes: HashSet<String> = HashSet::with_capacity(ordered.len());
        let mut missing_palettes: Vec<(String, PathBuf, String)> = Vec::new();
        for name in &ordered {
            let wp = root.join(name);
            if let Ok(key) = palette_cache_key(&wp, &policy_hash) {
                keep_palettes.insert(format!("{key}.json"));
                if load_palette_cache(&paths.palette_cache_dir, &key).is_none() {
                    missing_palettes.push((name.clone(), wp, key));
                }
            }
        }

        if opts.skip_on_battery && is_on_battery() {
            skipped_palettes_battery = true;
        } else if !missing_palettes.is_empty() {
            use rayon::prelude::*;
            let warmed = Mutex::new(0usize);
            let cache_dir = &paths.palette_cache_dir;
            pool.install(|| {
                missing_palettes.par_iter().for_each(|(name, wp, key)| {
                    match interpret_wallpaper(wp) {
                        Ok(out) => {
                            let sem = format_semantic_env(&out);
                            let glass_out = compute_glass(&sem, policy_text.as_deref(), Some(out.notes.polarity));
                            let glass = format_glass_env(&glass_out);
                            if save_palette_cache(cache_dir, key, &sem, &glass).is_ok() {
                                *warmed.lock().unwrap() += 1;
                            }
                        }
                        Err(err) => {
                            failed.lock().unwrap().push(format!("'{name}' (palette): {err}"));
                        }
                    }
                });
            });
            palettes_warmed = warmed.into_inner().unwrap();
        }

        let failed_empty = failed.lock().unwrap().is_empty();
        if errors.is_empty() && failed_empty {
            palettes_pruned = prune_palette_cache(&paths.palette_cache_dir, &keep_palettes);
        }
    }

    let failed_vec = failed.into_inner().unwrap();
    let removed = if errors.is_empty() && failed_vec.is_empty() {
        let keep: HashSet<String> = wanted_thumbs
            .values()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        prune_thumbnails(&paths.thumbs_dir, &keep)
    } else {
        0
    };

    Ok(SyncResult {
        complete: true,
        done: true,
        wallpapers: wanted_thumbs.len(),
        made,
        removed,
        palettes_warmed,
        palettes_pruned,
        skipped_palettes_battery,
        failed: failed_vec,
        errors,
    })
}

/// Build the canonical `palette.json` document shared by `preview` and `apply`.
pub fn build_palette_document(
    semantic_text: &str,
    glass_text: &str,
    start_ms: Option<i64>,
    duration_ms: u64,
    bezier: [f64; 4],
) -> Result<serde_json::Value> {
    let semantic = parse_env_str(semantic_text);
    let glass_env = parse_env_str(glass_text);

    let polarity = semantic
        .get("polarity")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s == "light" || s == "dark")
        .unwrap_or_else(|| "dark".to_string());
    let brightness: f64 = semantic
        .get("wallpaper_brightness")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.35);
    let swatches: Vec<String> = semantic
        .get("swatches")
        .map(|s| {
            s.split(',')
                .map(|x| x.trim().to_ascii_lowercase())
                .filter(|x| x.len() == 7 && x.starts_with('#') && x[1..].bytes().all(|b| b.is_ascii_hexdigit()))
                .collect()
        })
        .unwrap_or_default();

    let mut roles = serde_json::Map::new();
    for (k, v) in &semantic {
        if v.len() == 7 && v.starts_with('#') && v[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
            roles.insert(k.clone(), serde_json::Value::String(v.to_ascii_lowercase()));
        }
    }

    let mut surface = serde_json::Map::new();
    const SURFACE_KEYS: [&str; 11] = [
        "WASHI_ALPHA",
        "VEIL_ALPHA",
        "GRAIN_OPACITY",
        "SCRIM_ALPHA",
        "SHADOW_ALPHA",
        "BORDER_ALPHA",
        "BORDER_ACTIVE_ALPHA",
        "BLUR_VARIANT",
        "BLUR_SIZE",
        "BLUR_PASSES",
        "BLUR_NOISE",
    ];
    for key in SURFACE_KEYS {
        if let Some(raw) = glass_env.get(key) {
            let lower = key.to_ascii_lowercase();
            let val = if key == "BLUR_VARIANT" {
                serde_json::Value::String(raw.trim().to_ascii_lowercase())
            } else if key == "BLUR_SIZE" || key == "BLUR_PASSES" {
                serde_json::Value::Number(raw.parse::<i64>().unwrap_or(0).into())
            } else {
                serde_json::json!(raw.parse::<f64>().unwrap_or(0.0))
            };
            surface.insert(lower, val);
        }
    }

    let mut glass = serde_json::Map::new();
    for (k, raw) in &glass_env {
        let lower = k.to_ascii_lowercase();
        let norm = lower.strip_prefix("glass_").unwrap_or(&lower).to_string();
        let val = if norm == "blur_variant" {
            serde_json::Value::String(raw.trim().to_ascii_lowercase())
        } else if norm == "blur_size" || norm == "blur_passes" {
            serde_json::Value::Number(raw.parse::<i64>().unwrap_or(0).into())
        } else if let Ok(f) = raw.parse::<f64>() {
            serde_json::json!(f)
        } else {
            serde_json::Value::String(raw.clone())
        };
        glass.insert(norm, val);
    }

    if roles.is_empty() || surface.is_empty() {
        bail!("Palette output has no roles or no surface policy");
    }

    Ok(serde_json::json!({
        "polarity": polarity,
        "brightness": brightness,
        "swatches": swatches,
        "roles": roles,
        "surface": surface,
        "glass": glass,
        "transition": {
            "start": start_ms,
            "duration_ms": duration_ms,
            "bezier": bezier,
        }
    }))
}

pub fn parse_bezier(raw: &str) -> [f64; 4] {
    let nums: Vec<f64> = raw
        .split(',')
        .filter_map(|p| p.trim().parse::<f64>().ok())
        .collect();
    if nums.len() == 4 {
        [nums[0], nums[1], nums[2], nums[3]]
    } else {
        [0.33, 0.0, 0.18, 1.0]
    }
}

/// Fast in-process palette preview (hits `palette-cache`, no lock, no subprocess).
pub fn preview_wallpaper(
    wallpaper: &Path,
    paths: &ResolvedPaths,
    config: &KromaConfig,
) -> Result<serde_json::Value> {
    let abs = fs::canonicalize(wallpaper).unwrap_or_else(|_| wallpaper.to_path_buf());
    eligible(&abs, false)?;
    let policy_hash = policy_content_hash(&paths.glass_policy);
    let cache_key = palette_cache_key(&abs, &policy_hash).ok();

    let (semantic_text, glass_text) = if let Some(key) = &cache_key
        && let Some(hit) = load_palette_cache(&paths.palette_cache_dir, key)
    {
        (hit.semantic, hit.glass)
    } else {
        let out = interpret_wallpaper(&abs)?;
        let sem = format_semantic_env(&out);
        let policy_text = fs::read_to_string(&paths.glass_policy).ok();
        let g = compute_glass(&sem, policy_text.as_deref(), Some(out.notes.polarity));
        let glass = format_glass_env(&g);
        if let Some(key) = &cache_key {
            let _ = save_palette_cache(&paths.palette_cache_dir, key, &sem, &glass);
        }
        (sem, glass)
    };

    let doc = build_palette_document(
        &semantic_text,
        &glass_text,
        None,
        config.wallpaper.transition_ms,
        parse_bezier(&config.wallpaper.bezier),
    )?;
    Ok(serde_json::json!({
        "path": abs.to_string_lossy(),
        "palette": doc,
    }))
}

/// Move a library wallpaper to Trash via `gio trash` and immediately evict its thumbnail + palette cache.
pub fn trash_wallpaper(
    wallpaper: &Path,
    root: &Path,
    paths: &ResolvedPaths,
) -> Result<serde_json::Value> {
    let target = fs::canonicalize(wallpaper)
        .with_context(|| format!("cannot resolve {}", wallpaper.display()))?;
    let (entries, _) = discover(root, &paths.thumbs_dir)?;
    let found_name = ordered_wallpapers(&entries).into_iter().find(|name| {
        fs::canonicalize(root.join(name))
            .map(|p| p == target)
            .unwrap_or(false)
    });
    let Some(name) = found_name else {
        bail!("Not a wallpaper of the library: {}", wallpaper.display());
    };
    let path = root.join(&name);

    // Compute palette cache key before trashing so we can evict it immediately.
    let policy_hash = policy_content_hash(&paths.glass_policy);
    let pkey = palette_cache_key(&path, &policy_hash).ok();

    let status = Command::new("gio")
        .args(["trash", "--"])
        .arg(&path)
        .stdin(Stdio::null())
        .output()
        .context("failed to run `gio trash`")?;
    if !status.status.success() {
        let msg = String::from_utf8_lossy(&status.stderr);
        bail!("Could not move it to the Trash: {}", msg.trim());
    }

    let _ = discover(root, &paths.thumbs_dir);
    if let Some(key) = pkey {
        remove_file_quiet(&paths.palette_cache_dir.join(format!("{key}.json")));
    }

    Ok(serde_json::json!({
        "complete": true,
        "path": path.to_string_lossy(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::RgbImage;
    use tempfile::TempDir;

    fn test_paths(td: &TempDir) -> (KromaConfig, ResolvedPaths, PathBuf) {
        let wp_dir = td.path().join("Wallpapers");
        fs::create_dir_all(&wp_dir).unwrap();
        let cfg = KromaConfig::default();
        let mut paths = ResolvedPaths::discover(&cfg);
        paths.wallpapers_dir = wp_dir.clone();
        paths.thumbs_dir = td.path().join("cache/thumbs");
        paths.palette_cache_dir = td.path().join("cache/palette-cache");
        paths.state_dir = td.path().join("state");
        paths.glass_policy = td.path().join("glass-policy.conf");
        (cfg, paths, wp_dir)
    }

    #[test]
    fn sync_creates_both_caches_and_prunes_on_delete() {
        let td = TempDir::new().unwrap();
        let (cfg, paths, wp_dir) = test_paths(&td);

        let wp1 = wp_dir.join("a.png");
        let wp2 = wp_dir.join("b.png");
        RgbImage::from_pixel(320, 180, image::Rgb([30, 50, 90])).save(&wp1).unwrap();
        RgbImage::from_pixel(320, 180, image::Rgb([235, 230, 220])).save(&wp2).unwrap();

        let opts = SyncOptions {
            progress: false,
            include_palettes: true,
            jobs: Some(2),
            background: false,
            skip_on_battery: false,
            debounce_secs: 0,
        };
        let r1 = sync_caches(&wp_dir, &paths, &cfg, &opts).unwrap();
        assert_eq!(r1.wallpapers, 2);
        assert_eq!(r1.made, 2);
        assert_eq!(r1.palettes_warmed, 2);
        assert_eq!(r1.removed, 0);
        assert_eq!(r1.palettes_pruned, 0);

        // List returns both items ready with polarity & swatches.
        let listed = list_library(&wp_dir, &paths.thumbs_dir, &paths.state_dir).unwrap();
        assert_eq!(listed.items.len(), 2);
        assert!(listed.items.iter().all(|i| i.ready && i.polarity.is_some() && i.swatches.is_some()));

        // Preview hits palette cache cleanly.
        let prev = preview_wallpaper(&wp1, &paths, &cfg).unwrap();
        assert_eq!(prev["palette"]["polarity"], "dark");
        assert!(prev["palette"]["transition"]["start"].is_null());

        // Delete wp2 and re-sync: both thumbnail and palette cache are pruned!
        fs::remove_file(&wp2).unwrap();
        let r2 = sync_caches(&wp_dir, &paths, &cfg, &opts).unwrap();
        assert_eq!(r2.wallpapers, 1);
        assert_eq!(r2.made, 0);
        assert_eq!(r2.palettes_warmed, 0);
        assert_eq!(r2.palettes_pruned, 1);
    }
}

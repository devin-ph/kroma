//! Theme activation orchestrator: build, validate, stage, transition clock, commit, rollback,
//! detached post-phase, `kroma init`, and `kroma doctor`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::Builder as TempBuilder;

use crate::backends::{
    BackendKind, apply_wallpaper, command_exists, preflight, resolve_backend, verify_displayed,
    wait_ready,
};
use crate::cache::{
    atomic_write, ensure_private_dir, load_palette_cache, palette_cache_key, policy_content_hash,
    save_palette_cache,
};
use crate::color::Polarity;
use crate::config::{KromaConfig, ResolvedPaths};
use crate::glass::{compute_glass, format_glass_env};
use crate::library::{
    build_palette_document, current_wallpaper, discover, eligible, ordered_wallpapers, parse_bezier,
};
use crate::manifest::{
    Consumer, PIPELINE_OUTPUTS, Phase, Target, ValidatorKind, WriteMode, build_template_values,
    colloid_icon_theme, cursor_theme_for, load_manifest, login_screen_document, render_template,
};
use crate::palette::{format_semantic_env, interpret_wallpaper, parse_env_str};
use crate::reloaders::{
    ColorSchemeSync, ReloadContext, clear_error_notification, notify, reload_one,
};
use crate::validator::{validate_file, validate_kvantum_pair};

const LOCK_TIMEOUT_SECS: f64 = 120.0;
const STALE_AGE_SECS: u64 = 600;
const KVANTUM_MAX_GENERATIONS: usize = 16;

#[derive(Debug, Clone)]
pub struct ApplyOptions {
    pub output: Option<PathBuf>,
    pub palette_only: bool,
    pub generate_only: bool,
    pub reload_only: bool,
    pub post_job: Option<PathBuf>,
    pub backend_override: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PostJob {
    req_id: String,
    wallpaper: PathBuf,
    clock_epoch_ms: i64,
    backend: String,
}

#[derive(Debug)]
struct SavedTarget {
    path: PathBuf,
    in_place: bool,
    previous: Option<PreviousContent>,
}

#[derive(Debug)]
enum PreviousContent {
    File { bytes: Vec<u8>, mode: u32 },
    Symlink { target: PathBuf },
}

fn acquire_lock(state_dir: &Path, name: &str) -> Result<File> {
    ensure_private_dir(state_dir)?;
    let path = state_dir.join(name);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("cannot open lock {}", path.display()))?;
    let deadline = Instant::now() + Duration::from_secs_f64(LOCK_TIMEOUT_SECS);
    loop {
        // SAFETY: `file` holds a valid fd.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(file);
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for lock {name}");
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

fn new_request_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:06}-{}", now.as_secs(), now.subsec_micros(), std::process::id())
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn log_line(state_dir: &Path, msg: &str) {
    let _ = ensure_private_dir(state_dir);
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(state_dir.join("update.log"))
    {
        let ts = now_epoch_ms();
        let _ = writeln!(f, "[{ts}] {msg}");
    }
}

fn sweep_stale(state_dir: &Path) {
    let Ok(entries) = fs::read_dir(state_dir) else {
        return;
    };
    let cutoff = SystemTime::now().checked_sub(Duration::from_secs(STALE_AGE_SECS));
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with("build-") || name.starts_with("post-") || name.starts_with(".theme-")) {
            continue;
        }
        let Ok(meta) = entry.path().symlink_metadata() else { continue };
        if let (Some(cut), Ok(mtime)) = (cutoff, meta.modified())
            && mtime < cut
        {
            if meta.is_dir() {
                let _ = fs::remove_dir_all(entry.path());
            } else {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn snapshot_target(path: &Path) -> Option<PreviousContent> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(path).ok()?;
        Some(PreviousContent::Symlink { target })
    } else if meta.is_file() {
        let bytes = fs::read(path).ok()?;
        Some(PreviousContent::File {
            bytes,
            mode: meta.permissions().mode() & 0o777,
        })
    } else {
        None
    }
}

fn restore_target(saved: &SavedTarget) -> Result<()> {
    match &saved.previous {
        None => {
            let _ = fs::remove_file(&saved.path);
            Ok(())
        }
        Some(PreviousContent::Symlink { target }) => {
            let parent = saved.path.parent().context("target has no parent")?;
            let tmp = parent.join(format!(".restore-{}-{}", std::process::id(), now_epoch_ms()));
            let _ = fs::remove_file(&tmp);
            symlink(target, &tmp)?;
            fs::rename(&tmp, &saved.path)?;
            Ok(())
        }
        Some(PreviousContent::File { bytes, mode }) => {
            if saved.in_place {
                fs::write(&saved.path, bytes)?;
                let _ = fs::set_permissions(&saved.path, fs::Permissions::from_mode(*mode));
            } else {
                let parent = saved.path.parent().context("target has no parent")?;
                atomic_write(parent, ".restore-", ".tmp", &saved.path, bytes, *mode)?;
            }
            Ok(())
        }
    }
}

fn same_content(existing: &Path, new_bytes: &[u8], is_palette: bool) -> bool {
    let Ok(old_bytes) = fs::read(existing) else {
        return false;
    };
    if !is_palette {
        return old_bytes == new_bytes;
    }
    let (Ok(mut a), Ok(mut b)) = (
        serde_json::from_slice::<serde_json::Value>(&old_bytes),
        serde_json::from_slice::<serde_json::Value>(new_bytes),
    ) else {
        return false;
    };
    if let Some(obj) = a.as_object_mut() {
        obj.remove("transition");
    }
    if let Some(obj) = b.as_object_mut() {
        obj.remove("transition");
    }
    a == b
}

fn write_betterdiscord(target: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(target, content)?;
    // Enable theme in BetterDiscord/data/stable/themes.json if present.
    let text = String::from_utf8_lossy(content);
    let theme_name = text.lines().find_map(|line| {
        let trimmed = line.trim().trim_start_matches('*').trim();
        trimmed.strip_prefix("@name").map(|rest| rest.trim().to_string())
    });
    if let (Some(name), Some(bd_dir)) = (theme_name, target.parent().and_then(|p| p.parent())) {
        let themes_json = bd_dir.join("data/stable/themes.json");
        if themes_json.is_file()
            && let Ok(raw) = fs::read_to_string(&themes_json)
            && let Ok(mut map) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw)
        {
            let mut changed = false;
            if map.get(&name).and_then(|v| v.as_bool()) != Some(true) {
                map.insert(name.clone(), serde_json::Value::Bool(true));
                changed = true;
            }
            // Disable/remove legacy Wallust entry when Kroma theme is active.
            if name != "Wallust Washi & Shoji" && map.remove("Wallust Washi & Shoji").is_some() {
                changed = true;
            }
            if changed
                && let Ok(encoded) = serde_json::to_vec_pretty(&map)
                && let Some(parent) = themes_json.parent()
            {
                let _ = atomic_write(parent, ".bd-", ".json", &themes_json, &encoded, 0o644);
            }
        }
    }
    Ok(())
}

fn publish_kvantum(
    root: &Path,
    theme_name: &str,
    svg_path: &Path,
    kv_path: &Path,
    semantic: &BTreeMap<String, String>,
) -> Result<bool> {
    validate_file(svg_path, ValidatorKind::Kvantum)?;
    validate_file(kv_path, ValidatorKind::Kvantum)?;
    validate_kvantum_pair(svg_path, kv_path, semantic)?;

    fs::create_dir_all(root)?;
    let stable_link = root.join(theme_name);
    if let Ok(meta) = fs::symlink_metadata(&stable_link)
        && !meta.file_type().is_symlink()
    {
        bail!("{} exists and is not a symlink", stable_link.display());
    }

    let svg_bytes = fs::read(svg_path)?;
    let kv_bytes = fs::read(kv_path)?;
    let mut hasher = Sha256::new();
    hasher.update(&svg_bytes);
    hasher.update(b"\0");
    hasher.update(&kv_bytes);
    let gen_name = format!("{theme_name}-{}", hex::encode(hasher.finalize()));
    let gen_dir = root.join(&gen_name);

    let already_active = fs::read_link(&stable_link)
        .map(|p| p == Path::new(&gen_name))
        .unwrap_or(false);

    if !gen_dir.exists() {
        // Prune oldest unreferenced generations if at cap.
        let active_target = fs::read_link(&stable_link)
            .ok()
            .and_then(|p| p.to_str().map(String::from));
        let prefix = format!("{theme_name}-");
        let mut gens: Vec<(PathBuf, i64)> = fs::read_dir(root)?
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if !name.starts_with(&prefix) || active_target.as_deref() == Some(name.as_str()) {
                    return None;
                }
                let meta = e.path().symlink_metadata().ok()?;
                if meta.is_dir() {
                    Some((e.path(), meta.mtime()))
                } else {
                    None
                }
            })
            .collect();
        gens.sort_by_key(|(_, mtime)| *mtime);
        while gens.len() >= KVANTUM_MAX_GENERATIONS {
            let (old, _) = gens.remove(0);
            let _ = fs::remove_dir_all(old);
        }

        let staging = TempBuilder::new().prefix(".kroma-kv-").tempdir_in(root)?;
        let stage_path = staging.keep();
        fs::write(stage_path.join(format!("{theme_name}.svg")), &svg_bytes)?;
        fs::write(stage_path.join(format!("{theme_name}.kvconfig")), &kv_bytes)?;
        let _ = fs::set_permissions(&stage_path, fs::Permissions::from_mode(0o755));
        fs::rename(&stage_path, &gen_dir)?;
    }

    let kv_conf = root.join("kvantum.kvconfig");
    if !kv_conf.exists() {
        let body = format!("[General]\ntheme={theme_name}\n");
        let _ = atomic_write(root, ".kvconf-", ".tmp", &kv_conf, body.as_bytes(), 0o644);
    }

    if !already_active {
        let tmp_link = root.join(format!(".link-{}-{}", std::process::id(), now_epoch_ms()));
        let _ = fs::remove_file(&tmp_link);
        symlink(&gen_name, &tmp_link)?;
        fs::rename(&tmp_link, &stable_link)?;
    }
    Ok(!already_active)
}

struct BuildResult {
    built: Vec<Consumer>,
    warnings: Vec<String>,
    polarity: Polarity,
}

fn build_consumers(
    wallpaper: &Path,
    dir: &Path,
    consumers: &[Consumer],
    paths: &ResolvedPaths,
    config: &KromaConfig,
    log_buf: &mut Vec<String>,
) -> Result<BuildResult> {
    fs::create_dir_all(dir)?;
    let policy_hash = policy_content_hash(&paths.glass_policy);
    let cache_key = palette_cache_key(wallpaper, &policy_hash).ok();

    let (semantic_text, glass_text) = if let Some(key) = &cache_key
        && let Some(hit) = load_palette_cache(&paths.palette_cache_dir, key)
    {
        log_buf.push("[palette-cache] hit".to_string());
        (hit.semantic, hit.glass)
    } else {
        let out = interpret_wallpaper(wallpaper)?;
        let sem = format_semantic_env(&out);
        let policy_text = fs::read_to_string(&paths.glass_policy).ok();
        let g = compute_glass(&sem, policy_text.as_deref(), Some(out.notes.polarity));
        let glass = format_glass_env(&g);
        if let Some(key) = &cache_key {
            let _ = save_palette_cache(&paths.palette_cache_dir, key, &sem, &glass);
        }
        log_buf.push(format!("[palette-cache] miss ({})", out.notes.polarity));
        (sem, glass)
    };

    fs::write(dir.join("semantic.env"), &semantic_text)?;
    fs::write(dir.join("glass.env"), &glass_text)?;

    let semantic = parse_env_str(&semantic_text);
    let glass = parse_env_str(&glass_text);
    let polarity = semantic
        .get("polarity")
        .and_then(|s| Polarity::from_str_opt(s))
        .unwrap_or(Polarity::Dark);

    let palette_doc = build_palette_document(
        &semantic_text,
        &glass_text,
        None,
        config.wallpaper.transition_ms,
        parse_bezier(&config.wallpaper.bezier),
    )?;
    fs::write(dir.join("palette.json"), serde_json::to_vec_pretty(&palette_doc)?)?;

    let login_doc = login_screen_document(&palette_doc, wallpaper)?;
    fs::write(dir.join("login-screen.json"), serde_json::to_vec_pretty(&login_doc)?)?;

    let icon_seed = semantic
        .get("dark_accent")
        .or_else(|| semantic.get("accent"))
        .map(String::as_str)
        .unwrap_or("#5294e2");
    let icon_theme = colloid_icon_theme(polarity, icon_seed, &paths.xdg_data);
    fs::write(dir.join("icon-theme"), format!("{icon_theme}\n"))?;
    fs::write(dir.join("cursor-theme"), format!("{}\n", cursor_theme_for(polarity)))?;

    let values = build_template_values(&semantic, &glass);
    let mut built = Vec::new();
    let mut warnings = Vec::new();

    for consumer in consumers {
        let res: Result<()> = (|| {
            for tpl in &consumer.templates {
                if !PIPELINE_OUTPUTS.contains(&tpl.as_str()) {
                    let src_path = paths.templates_dir.join(tpl);
                    let src = fs::read_to_string(&src_path)
                        .with_context(|| format!("template unavailable: {}", src_path.display()))?;
                    let rendered = render_template(&src, &values, tpl)?;
                    fs::write(dir.join(tpl), rendered)?;
                }
                validate_file(&dir.join(tpl), consumer.validator)?;
            }
            if consumer.validator == ValidatorKind::Kvantum {
                let svg = consumer.templates.iter().find(|t| t.ends_with(".svg")).unwrap();
                let kv = consumer.templates.iter().find(|t| t.ends_with(".kvconfig")).unwrap();
                validate_kvantum_pair(&dir.join(svg), &dir.join(kv), &semantic)?;
            }
            Ok(())
        })();

        match res {
            Ok(()) => built.push(consumer.clone()),
            Err(err) => {
                if consumer.required {
                    return Err(err).with_context(|| format!("required consumer {:?} failed", consumer.name));
                }
                for tpl in &consumer.templates {
                    if !PIPELINE_OUTPUTS.contains(&tpl.as_str()) {
                        let _ = fs::remove_file(dir.join(tpl));
                    }
                }
                warnings.push(format!("{}: {err}", consumer.name));
            }
        }
    }

    Ok(BuildResult {
        built,
        warnings,
        polarity,
    })
}

fn dispatch_reloads(
    consumers: &[Consumer],
    changed: Option<&HashSet<String>>,
    ctx: &ReloadContext<'_>,
) -> (Vec<String>, Vec<String>, Vec<Consumer>) {
    let mut active: Vec<Consumer> = consumers
        .iter()
        .filter(|c| c.reload.is_some() && changed.is_none_or(|set| set.contains(&c.name)))
        .cloned()
        .collect();
    if active.is_empty() {
        return (Vec::new(), Vec::new(), Vec::new());
    }

    let req_failures: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let warnings: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let notified: Mutex<Vec<Consumer>> = Mutex::new(Vec::new());

    std::thread::scope(|s| {
        for consumer in &active {
            let rf = &req_failures;
            let wf = &warnings;
            let nf = &notified;
            s.spawn(move || match reload_one(consumer, ctx) {
                Ok(true) => nf.lock().unwrap().push(consumer.clone()),
                Ok(false) => {}
                Err(err) => {
                    let msg = format!("{}: {err}", consumer.name);
                    if consumer.required {
                        rf.lock().unwrap().push(msg);
                    } else {
                        wf.lock().unwrap().push(msg);
                    }
                }
            });
        }
    });

    active.clear();
    (
        req_failures.into_inner().unwrap(),
        warnings.into_inner().unwrap(),
        notified.into_inner().unwrap(),
    )
}

fn commit_target_bytes(
    target: &Target,
    bytes: &[u8],
    is_palette: bool,
    xdg_config: &Path,
    committed: &mut Vec<SavedTarget>,
) -> Result<bool> {
    let abs = target.abs_path(xdg_config);
    if same_content(&abs, bytes, is_palette) {
        return Ok(false);
    }
    let saved = SavedTarget {
        path: abs.clone(),
        in_place: target.write == WriteMode::BetterDiscord,
        previous: snapshot_target(&abs),
    };
    match target.write {
        WriteMode::Atomic => {
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent)?;
                atomic_write(parent, ".theme-", ".tmp", &abs, bytes, 0o600)?;
            }
        }
        WriteMode::BetterDiscord => write_betterdiscord(&abs, bytes)?,
        WriteMode::KvantumGeneration => return Ok(false),
    }
    committed.push(saved);
    Ok(true)
}

fn stamp_palette_bytes(raw: &[u8], start_ms: Option<i64>, duration_ms: u64) -> Result<Vec<u8>> {
    let mut val: serde_json::Value = serde_json::from_slice(raw)?;
    if let Some(tr) = val.get_mut("transition").and_then(|v| v.as_object_mut()) {
        tr.insert("start".into(), start_ms.map(serde_json::Value::from).unwrap_or(serde_json::Value::Null));
        tr.insert("duration_ms".into(), serde_json::Value::from(duration_ms));
    }
    Ok(serde_json::to_vec_pretty(&val)?)
}

fn run_post_phase(
    job_dir: &Path,
    consumers: &[Consumer],
    wallpaper: &Path,
    backend: BackendKind,
    paths: &ResolvedPaths,
    config: &KromaConfig,
    file_only: bool,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let semantic = fs::read_to_string(job_dir.join("semantic.env"))
        .map(|s| parse_env_str(&s))
        .unwrap_or_default();
    let polarity = semantic
        .get("polarity")
        .and_then(|s| Polarity::from_str_opt(s))
        .unwrap_or(Polarity::Dark);

    let post_consumers: Vec<Consumer> = consumers
        .iter()
        .filter(|c| c.phase == Phase::Post)
        .cloned()
        .collect();
    let mut changed = HashSet::new();
    let mut dummy_committed = Vec::new();

    for c in &post_consumers {
        // Kvantum generation targets
        for kt in c.kvantum_targets(&paths.xdg_config) {
            if let (Some(svg), Some(kv)) = (
                c.templates.iter().find(|t| t.ends_with(".svg")),
                c.templates.iter().find(|t| t.ends_with(".kvconfig")),
            ) {
                let theme_name = if paths.using_legacy_wallust_dir {
                    "Wallust"
                } else {
                    config.theme.name.as_str()
                };
                match publish_kvantum(
                    &kt.abs_path(&paths.xdg_config),
                    theme_name,
                    &job_dir.join(svg),
                    &job_dir.join(kv),
                    &semantic,
                ) {
                    Ok(true) => {
                        changed.insert(c.name.clone());
                    }
                    Ok(false) => {}
                    Err(err) => warnings.push(format!("{} publish failed: {err}", c.name)),
                }
            }
        }
        // Regular file targets
        for t in c.file_targets(&paths.xdg_config, Some(polarity)) {
            if let Some(tpl) = &t.template
                && let Ok(bytes) = fs::read(job_dir.join(tpl))
            {
                match commit_target_bytes(t, &bytes, tpl == "palette.json", &paths.xdg_config, &mut dummy_committed) {
                    Ok(true) => {
                        changed.insert(c.name.clone());
                    }
                    Ok(false) => {}
                    Err(err) => warnings.push(format!("{} commit failed: {err}", c.name)),
                }
            }
        }
    }

    let ctx = ReloadContext {
        config,
        paths,
        clock: None,
        scheme_sync: Arc::new(ColorSchemeSync::default()),
        file_only,
    };
    let (_, rel_warnings, _) = dispatch_reloads(&post_consumers, Some(&changed), &ctx);
    warnings.extend(rel_warnings);

    if !file_only
        && let Err(err) = verify_displayed(backend, wallpaper, 3.0)
    {
        warnings.push(err.to_string());
    }
    warnings
}

/// Main entry point for `kroma apply`.
pub fn apply(
    wallpaper: Option<PathBuf>,
    opts: &ApplyOptions,
    config: &KromaConfig,
    paths: &ResolvedPaths,
) -> Result<()> {
    // Internal detached `--post JOB` handler.
    if let Some(job_dir) = &opts.post_job {
        let res = (|| -> Result<()> {
            let job: PostJob = serde_json::from_str(&fs::read_to_string(job_dir.join("job.json"))?)?;
            let wake_ms = job.clock_epoch_ms + config.wallpaper.transition_ms as i64;
            let now = now_epoch_ms();
            if wake_ms > now {
                std::thread::sleep(Duration::from_millis((wake_ms - now) as u64));
            }
            let _post_lock = acquire_lock(&paths.state_dir, "post.lock")?;
            let is_superseded = || -> bool {
                if !job.wallpaper.is_file() {
                    return true;
                }
                if let Ok(latest_req) = fs::read_to_string(paths.state_dir.join("latest-request"))
                    && latest_req.trim() != job.req_id
                {
                    return true;
                }
                if let Ok(latest_act) = fs::read_to_string(paths.state_dir.join("latest-activation"))
                    && latest_act.trim() != job.req_id
                {
                    return true;
                }
                false
            };
            if is_superseded() {
                return Ok(());
            }
            let consumers = load_manifest(&paths.manifest)?;
            let backend = resolve_backend(&job.backend)?;
            let warnings = run_post_phase(job_dir, &consumers, &job.wallpaper, backend, paths, config, false);
            if is_superseded() {
                return Ok(());
            }
            for w in &warnings {
                log_line(&paths.state_dir, &format!("[post warning] {w}"));
            }
            if !warnings.is_empty() {
                notify(paths, "normal", "kroma post warning", &warnings.join("\n"), false);
            }
            Ok(())
        })();
        let _ = fs::remove_dir_all(job_dir);
        return res;
    }

    let consumers = load_manifest(&paths.manifest)?;

    // `--reload-only`: reload every consumer ignoring changed state.
    if opts.reload_only {
        let _lock = acquire_lock(&paths.state_dir, "update.lock")?;
        let ctx = ReloadContext {
            config,
            paths,
            clock: None,
            scheme_sync: Arc::new(ColorSchemeSync::default()),
            file_only: false,
        };
        let (req_err, warnings, _) = dispatch_reloads(&consumers, None, &ctx);
        let all: Vec<String> = req_err.into_iter().chain(warnings).collect();
        if all.is_empty() {
            clear_error_notification(paths);
            return Ok(());
        }
        notify(paths, "normal", "kroma reload warnings", &all.join("\n"), false);
        bail!("reload finished with warnings: {}", all.join("; "));
    }

    // `--output DIR` (preview / palette-only): no lock, no IPC, no notifications.
    if let Some(out_dir) = &opts.output {
        let wp = wallpaper.context("wallpaper path required with --output")?;
        let wp_real = fs::canonicalize(&wp)?;
        let filtered: Vec<Consumer> = if opts.palette_only {
            consumers
                .into_iter()
                .filter(|c| c.templates.len() == 1 && c.templates[0] == "palette.json")
                .collect()
        } else {
            consumers
        };
        let mut log_buf = Vec::new();
        let res = build_consumers(&wp_real, out_dir, &filtered, paths, config, &mut log_buf)?;
        for w in res.warnings {
            eprintln!("[kroma warning] {w}");
        }
        return Ok(());
    }

    // Normal `apply` or `--generate-only`.
    let wp = match wallpaper {
        Some(p) => fs::canonicalize(&p).with_context(|| format!("cannot resolve {}", p.display()))?,
        None if opts.generate_only => {
            let cur = current_wallpaper(&paths.state_dir)
                .context("no current-wallpaper recorded for --generate-only")?;
            PathBuf::from(cur)
        }
        None => bail!("wallpaper path required"),
    };
    eligible(&wp, true)?;

    let req_id = new_request_id();
    ensure_private_dir(&paths.state_dir)?;
    if !opts.generate_only {
        let _ = atomic_write(
            &paths.state_dir,
            ".req-",
            ".tmp",
            &paths.state_dir.join("latest-request"),
            format!("{req_id}\n").as_bytes(),
            0o600,
        );
    }

    let _lock = acquire_lock(&paths.state_dir, "update.lock")?;
    sweep_stale(&paths.state_dir);

    if !opts.generate_only
        && let Ok(latest) = fs::read_to_string(paths.state_dir.join("latest-request"))
        && latest.trim() != req_id
    {
        return Ok(());
    }

    let build_dir = TempBuilder::new()
        .prefix("build-")
        .tempdir_in(&paths.state_dir)?
        .keep();
    let mut log_buf = Vec::new();

    let activation_result = (|| -> Result<Vec<String>> {
        let built = build_consumers(&wp, &build_dir, &consumers, paths, config, &mut log_buf)?;
        let mut warnings = built.warnings;

        if !opts.generate_only
            && let Ok(latest) = fs::read_to_string(paths.state_dir.join("latest-request"))
            && latest.trim() != req_id
        {
            return Ok(warnings);
        }

        let backend_name = opts
            .backend_override
            .as_deref()
            .unwrap_or(&config.wallpaper.backend);
        let backend = resolve_backend(backend_name)?;
        if !opts.generate_only {
            preflight(backend)?;
        }

        let prev_wp = current_wallpaper(&paths.state_dir).map(PathBuf::from);
        let mut committed: Vec<SavedTarget> = Vec::new();
        let mut notified: Vec<Consumer> = Vec::new();

        // Start wallpaper transition & clock.
        if !opts.generate_only {
            apply_wallpaper(backend, &wp, &config.wallpaper, false)?;
        }
        let lag_ms = std::env::var("THEME_WALLPAPER_LAG_MS")
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .map(|v| v.clamp(-500, 1000))
            .unwrap_or(config.wallpaper.wallpaper_lag_ms);
        let clock_instant = Instant::now();
        let clock_epoch_ms = now_epoch_ms() + lag_ms;
        let duration_ms = if opts.generate_only { 0 } else { config.wallpaper.transition_ms };

        let commit_and_tell = |phases: &[Phase],
                               committed: &mut Vec<SavedTarget>,
                               notified: &mut Vec<Consumer>,
                               warnings: &mut Vec<String>,
                               scheme_sync: Arc<ColorSchemeSync>|
         -> Result<()> {
            let group: Vec<Consumer> = built
                .built
                .iter()
                .filter(|c| phases.contains(&c.phase))
                .cloned()
                .collect();
            let mut changed = HashSet::new();
            for c in &group {
                for t in c.file_targets(&paths.xdg_config, Some(built.polarity)) {
                    let Some(tpl) = &t.template else { continue };
                    let raw = fs::read(build_dir.join(tpl))?;
                    let bytes = if tpl == "palette.json" {
                        stamp_palette_bytes(&raw, Some(clock_epoch_ms), duration_ms)?
                    } else {
                        raw
                    };
                    match commit_target_bytes(t, &bytes, tpl == "palette.json", &paths.xdg_config, committed) {
                        Ok(true) => {
                            changed.insert(c.name.clone());
                        }
                        Ok(false) => {}
                        Err(err) => {
                            if c.required {
                                return Err(err);
                            }
                            warnings.push(format!("{} commit failed: {err}", c.name));
                        }
                    }
                }
            }
            if !opts.generate_only {
                let ctx = ReloadContext {
                    config,
                    paths,
                    clock: Some(clock_instant),
                    scheme_sync,
                    file_only: false,
                };
                let (req_err, rel_warn, told) = dispatch_reloads(&group, Some(&changed), &ctx);
                notified.extend(told);
                warnings.extend(rel_warn);
                if !req_err.is_empty() {
                    bail!("required reload failed: {}", req_err.join("; "));
                }
            }
            Ok(())
        };

        let scheme_sync = Arc::new(ColorSchemeSync::default());
        let step_result: Result<()> = (|| {
            // Step 1: animate + on-launch at clock +0ms.
            commit_and_tell(
                &[Phase::Animate, Phase::OnLaunch],
                &mut committed,
                &mut notified,
                &mut warnings,
                Arc::clone(&scheme_sync),
            )?;

            // Record current-wallpaper atomically.
            let cw_path = paths.state_dir.join("current-wallpaper");
            let cw_saved = SavedTarget {
                path: cw_path.clone(),
                in_place: false,
                previous: snapshot_target(&cw_path),
            };
            atomic_write(
                &paths.state_dir,
                ".cw-",
                ".tmp",
                &cw_path,
                format!("{}\n", wp.display()).as_bytes(),
                0o600,
            )?;
            committed.push(cw_saved);

            // Step 2: midpoint at clock +320ms.
            if !opts.generate_only {
                let target_elapsed = Duration::from_millis(config.wallpaper.midpoint_ms);
                let elapsed = clock_instant.elapsed();
                if target_elapsed > elapsed {
                    std::thread::sleep(target_elapsed - elapsed);
                }
            }
            commit_and_tell(
                &[Phase::Midpoint],
                &mut committed,
                &mut notified,
                &mut warnings,
                Arc::clone(&scheme_sync),
            )?;
            Ok(())
        })();

        if let Err(err) = step_result {
            // Full reverse-order rollback.
            let mut recovery_failed = false;
            for saved in committed.iter().rev() {
                if restore_target(saved).is_err() {
                    recovery_failed = true;
                }
            }
            if !opts.generate_only
                && let Some(prev) = &prev_wp
                && prev.is_file()
            {
                let _ = apply_wallpaper(backend, prev, &config.wallpaper, true);
            }
            let ctx = ReloadContext {
                config,
                paths,
                clock: None,
                scheme_sync: Arc::new(ColorSchemeSync::default()),
                file_only: false,
            };
            let _ = dispatch_reloads(&notified, None, &ctx);
            if recovery_failed {
                bail!("Theme activation failed ({err}) and recovery was incomplete");
            }
            return Err(err);
        }

        // Record latest-activation and schedule or run post phase.
        let _ = atomic_write(
            &paths.state_dir,
            ".act-",
            ".tmp",
            &paths.state_dir.join("latest-activation"),
            format!("{req_id}\n").as_bytes(),
            0o600,
        );

        if opts.generate_only {
            let _post_lock = acquire_lock(&paths.state_dir, "post.lock")?;
            let post_warn = run_post_phase(&build_dir, &built.built, &wp, backend, paths, config, true);
            warnings.extend(post_warn);
        } else {
            // Move build_dir -> post-XXXX/ and spawn detached `kroma apply --post <dir>`.
            let post_dir = paths.state_dir.join(format!("post-{req_id}"));
            fs::rename(&build_dir, &post_dir)?;
            let job = PostJob {
                req_id: req_id.clone(),
                wallpaper: wp.clone(),
                clock_epoch_ms,
                backend: backend.as_str().to_string(),
            };
            fs::write(post_dir.join("job.json"), serde_json::to_vec(&job)?)?;
            if let Ok(exe) = std::env::current_exe() {
                let mut cmd = Command::new(exe);
                cmd.args(["apply", "--post"])
                    .arg(&post_dir)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                // SAFETY: `setsid()` is async-signal-safe.
                unsafe {
                    cmd.pre_exec(|| {
                        libc::setsid();
                        Ok(())
                    });
                }
                let _ = cmd.spawn();
            }
        }

        Ok(warnings)
    })();

    if build_dir.exists() {
        let _ = fs::remove_dir_all(&build_dir);
    }

    for line in &log_buf {
        log_line(&paths.state_dir, line);
    }

    match activation_result {
        Ok(warnings) => {
            if !opts.generate_only {
                clear_error_notification(paths);
                if !warnings.is_empty() {
                    notify(paths, "normal", "kroma warnings", &warnings.join("\n"), false);
                }
            }
            for w in &warnings {
                eprintln!("[kroma warning] {w}");
            }
            Ok(())
        }
        Err(err) => {
            log_line(&paths.state_dir, &format!("[error] {err:#}"));
            if !opts.generate_only {
                notify(paths, "critical", "kroma activation failed", &err.to_string(), true);
            }
            Err(err)
        }
    }
}

/// Pick a random valid wallpaper different from `current-wallpaper` and apply it.
pub fn apply_random(root: &Path, config: &KromaConfig, paths: &ResolvedPaths) -> Result<()> {
    let (entries, errors) = discover(root, &paths.thumbs_dir)?;
    if let Some(first) = errors.first() {
        eprintln!("Skipped {} invalid/unavailable candidates: {first}", errors.len());
    }
    let all: Vec<PathBuf> = ordered_wallpapers(&entries)
        .into_iter()
        .map(|n| root.join(n))
        .collect();
    if all.is_empty() {
        bail!("No valid wallpapers found in {}", root.display());
    }
    let active = current_wallpaper(&paths.state_dir)
        .and_then(|p| fs::canonicalize(p).ok());
    let pool: Vec<&PathBuf> = all
        .iter()
        .filter(|p| fs::canonicalize(p).ok() != active)
        .collect();
    let choices = if pool.is_empty() { all.iter().collect() } else { pool };
    // Simple high-resolution time + pid entropy (no extra crate needed).
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
        ^ (u64::from(std::process::id()) << 32);
    let picked = choices[(seed as usize) % choices.len()].clone();
    apply(
        Some(picked),
        &ApplyOptions {
            output: None,
            palette_only: false,
            generate_only: false,
            reload_only: false,
            post_job: None,
            backend_override: None,
        },
        config,
        paths,
    )
}

/// Restore the last active wallpaper on session login (replaces `wallpaper-restore`).
pub fn restore_wallpaper(root: &Path, config: &KromaConfig, paths: &ResolvedPaths) -> Result<()> {
    let backend = resolve_backend(&config.wallpaper.backend)?;
    if !wait_ready(backend, 5.0) {
        bail!("{} daemon failed to become ready for wallpaper restoration", backend.as_str());
    }
    match current_wallpaper(&paths.state_dir) {
        None => {
            // First login: activate first valid wallpaper in library.
            let (entries, _) = discover(root, &paths.thumbs_dir)?;
            let mut names = ordered_wallpapers(&entries);
            names.sort();
            let Some(first) = names.first() else {
                return Ok(());
            };
            apply(
                Some(root.join(first)),
                &ApplyOptions {
                    output: None,
                    palette_only: false,
                    generate_only: false,
                    reload_only: false,
                    post_job: None,
                    backend_override: None,
                },
                config,
                paths,
            )
        }
        Some(wp_str) => {
            let wp = PathBuf::from(&wp_str);
            if !wp.is_file() {
                return apply_random(root, config, paths);
            }
            apply_wallpaper(backend, &wp, &config.wallpaper, true)?;
            verify_displayed(backend, &wp, 3.0)?;
            Ok(())
        }
    }
}

/// Scaffold a clean starter `~/.config/kroma/` on a fresh Linux machine (`kroma init`).
pub fn init_config(paths: &ResolvedPaths, force: bool) -> Result<()> {
    let dir = paths.xdg_config.join("kroma");
    let tpl_dir = dir.join("templates");
    fs::create_dir_all(&tpl_dir)?;

    let cfg_path = dir.join("config.toml");
    if force || !cfg_path.exists() {
        let text = toml::to_string_pretty(&KromaConfig::default())?;
        fs::write(&cfg_path, text)?;
        println!("Created {}", cfg_path.display());
    }

    let glass_path = dir.join("glass-policy.conf");
    if force || !glass_path.exists() {
        fs::write(
            &glass_path,
            "# Kroma Surface & Glass Policy\nmode=auto\n",
        )?;
        println!("Created {}", glass_path.display());
    }

    let manifest_path = dir.join("consumers.toml");
    if force || !manifest_path.exists() {
        fs::write(
            &manifest_path,
            r#"# Kroma Consumer Manifest
[[consumer]]
name = "Palette output"
template = "palette.json"
targets = ["theme-generated/palette.json"]
required = true
validator = "json"
phase = "animate"

[[consumer]]
name = "Semantic palette"
template = "semantic.env"
targets = ["theme-generated/semantic.env"]
required = true
validator = "none"
phase = "animate"

[[consumer]]
name = "Glass policy"
template = "glass.env"
targets = ["theme-generated/glass.env"]
required = true
validator = "none"
phase = "animate"
"#,
        )?;
        println!("Created {}", manifest_path.display());
    }
    Ok(())
}

/// Print a concise system & cache health report (`kroma doctor`).
pub fn doctor(config: &KromaConfig, paths: &ResolvedPaths) -> Result<()> {
    let backend = resolve_backend(&config.wallpaper.backend)?;
    println!("kroma {}", env!("CARGO_PKG_VERSION"));
    println!("  config_dir     : {} {}", paths.config_dir.display(), if paths.using_legacy_wallust_dir { "(legacy wallust fallback)" } else { "" });
    println!("  manifest       : {} ({})", paths.manifest.display(), if paths.manifest.is_file() { "ok" } else { "missing" });
    println!("  wallpapers_dir : {} ({})", paths.wallpapers_dir.display(), if paths.wallpapers_dir.is_dir() { "ok" } else { "missing" });
    println!("  generated_dir  : {}", paths.generated_dir.display());
    println!("  backend        : {} (configured: {})", backend.as_str(), config.wallpaper.backend);
    println!("  theme_name     : {}", config.theme.name);

    let tools: HashMap<&str, bool> = ["awww", "swww", "hyprctl", "luac", "gsettings", "gio", "notify-send"]
        .into_iter()
        .map(|t| (t, command_exists(t)))
        .collect();
    let avail: Vec<&str> = tools.iter().filter(|&(_, &ok)| ok).map(|(&k, _)| k).collect();
    println!("  detected_tools : {}", avail.join(", "));

    if paths.wallpapers_dir.is_dir()
        && let Ok((entries, errors)) = discover(&paths.wallpapers_dir, &paths.thumbs_dir)
    {
        let valid = ordered_wallpapers(&entries);
        let thumbs_ready = valid
            .iter()
            .filter(|n| {
                let e = &entries[*n];
                crate::cache::thumb_path(&paths.thumbs_dir, &paths.wallpapers_dir.join(n), e.size, e.mtime).is_file()
            })
            .count();
        let policy_hash = policy_content_hash(&paths.glass_policy);
        let palettes_ready = valid
            .iter()
            .filter(|n| {
                palette_cache_key(&paths.wallpapers_dir.join(n), &policy_hash)
                    .ok()
                    .and_then(|k| load_palette_cache(&paths.palette_cache_dir, &k))
                    .is_some()
            })
            .count();
        println!(
            "  library        : {} valid ({} errors) | thumbs {}/{} | palettes {}/{}",
            valid.len(),
            errors.len(),
            thumbs_ready,
            valid.len(),
            palettes_ready,
            valid.len()
        );
    }
    Ok(())
}

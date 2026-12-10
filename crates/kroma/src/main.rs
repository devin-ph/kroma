use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use kroma::color::Polarity;
use kroma::config::load_config;
use kroma::engine::{ApplyOptions, apply, apply_random, doctor, init_config, restore_wallpaper};
use kroma::glass::{compute_glass_from_files, format_glass_env};
use kroma::library::{
    SyncOptions, list_library, preview_wallpaper, sync_caches, trash_wallpaper,
};
use kroma::palette::{STATUS_ANCHORS, format_semantic_env, interpret_wallpaper};

#[derive(Parser)]
#[command(name = "kroma", version, about = "OKLCH semantic palette & synchronized theme engine")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Apply a wallpaper and synchronize all configured desktop consumers
    Apply {
        /// Wallpaper image path (optional with --generate-only, --reload-only, or --post)
        wallpaper: Option<PathBuf>,
        /// Build outputs into an isolated directory without touching the live desktop
        #[arg(long)]
        output: Option<PathBuf>,
        /// Build only palette.json (requires --output)
        #[arg(long)]
        palette_only: bool,
        /// Regenerate files for current wallpaper without IPC/animation
        #[arg(long)]
        generate_only: bool,
        /// Reload every consumer without rebuilding
        #[arg(long)]
        reload_only: bool,
        /// Override wallpaper backend (auto|awww|swww|hyprpaper|swaybg|feh|none)
        #[arg(long)]
        backend: Option<String>,
        /// Internal detached post-phase job directory
        #[arg(long, hide = true)]
        post: Option<PathBuf>,
    },
    /// Extract OKLCH semantic palette from a wallpaper
    Palette {
        wallpaper: PathBuf,
        #[arg(long, value_enum, default_value_t = PaletteFormat::Env)]
        format: PaletteFormat,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Compute Washi/Shoji surface & glass policy from semantic.env
    Glass {
        semantic: PathBuf,
        #[arg(long)]
        policy: Option<PathBuf>,
        #[arg(long, value_enum)]
        polarity: Option<PolarityArg>,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Preview the palette.json a wallpaper would produce (uses palette cache, no lock)
    Preview {
        wallpaper: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Pre-warm and prune both thumbnail and palette caches across the wallpaper library
    Sync {
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(short, long)]
        jobs: Option<usize>,
        #[arg(long)]
        background: bool,
        #[arg(long)]
        skip_on_battery: bool,
        #[arg(long, default_value_t = 0)]
        debounce: u64,
        #[arg(long)]
        progress: bool,
        #[arg(long)]
        json: bool,
    },
    /// Wallpaper library operations (compatible with Quickshell Picker)
    Library {
        #[arg(long)]
        root: Option<PathBuf>,
        #[command(subcommand)]
        action: LibraryAction,
    },
    /// Scaffold starter ~/.config/kroma/ configuration files
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Diagnose config, backend, tools, and cache health
    Doctor,
}

#[derive(Subcommand)]
enum LibraryAction {
    /// List all valid wallpapers newest-first with thumbnail & colour metadata
    List {
        #[arg(long)]
        json: bool,
    },
    /// Generate missing thumbnails and prune stale ones
    Thumbnails {
        #[arg(long)]
        progress: bool,
        #[arg(long)]
        with_palettes: bool,
        #[arg(short, long)]
        jobs: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Pre-warm and prune both thumbnails and palette cache
    Sync {
        #[arg(short, long)]
        jobs: Option<usize>,
        #[arg(long)]
        background: bool,
        #[arg(long)]
        skip_on_battery: bool,
        #[arg(long, default_value_t = 0)]
        debounce: u64,
        #[arg(long)]
        progress: bool,
        #[arg(long)]
        json: bool,
    },
    /// Preview the palette applying PATH would produce
    Preview {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Move PATH to Trash (`gio trash`) and evict its thumbnail + palette cache
    Trash {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Apply a specific wallpaper from the library
    Apply {
        path: PathBuf,
    },
    /// Pick and apply a random wallpaper different from the current one
    Random,
    /// Restore the last active wallpaper on session start
    Restore,
}

#[derive(Copy, Clone, ValueEnum)]
enum PaletteFormat {
    Env,
    Json,
}

#[derive(Copy, Clone, ValueEnum)]
enum PolarityArg {
    Light,
    Dark,
}

impl From<PolarityArg> for Polarity {
    fn from(value: PolarityArg) -> Self {
        match value {
            PolarityArg::Light => Polarity::Light,
            PolarityArg::Dark => Polarity::Dark,
        }
    }
}

fn print_sync_result(res: &kroma::library::SyncResult, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(res)?);
    } else {
        if let Some(first) = res.failed.first() {
            eprintln!("Skipped {} wallpapers: {first}", res.failed.len());
        }
        println!(
            "Thumbnails: {} made, {} removed | Palettes: {} warmed, {} pruned | {} wallpapers.",
            res.made, res.removed, res.palettes_warmed, res.palettes_pruned, res.wallpapers
        );
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let (cfg, paths) = load_config()?;

    match cli.command {
        Command::Apply {
            wallpaper,
            output,
            palette_only,
            generate_only,
            reload_only,
            backend,
            post,
        } => {
            apply(
                wallpaper,
                &ApplyOptions {
                    output,
                    palette_only,
                    generate_only,
                    reload_only,
                    post_job: post,
                    backend_override: backend,
                },
                &cfg,
                &paths,
            )?;
        }
        Command::Palette { wallpaper, format, output } => {
            let out = interpret_wallpaper(&wallpaper)?;
            let rendered = match format {
                PaletteFormat::Env => format_semantic_env(&out),
                PaletteFormat::Json => {
                    let roles: serde_json::Map<String, serde_json::Value> = out
                        .roles
                        .iter()
                        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.to_hex())))
                        .chain(out.dark_roles.iter().map(|(k, v)| {
                            (format!("dark_{k}"), serde_json::Value::String(v.to_hex()))
                        }))
                        .collect();
                    let doc = serde_json::json!({
                        "polarity": out.notes.polarity,
                        "brightness": (out.notes.brightness * 10_000.0).round_ties_even() / 10_000.0,
                        "swatches": out.notes.swatches,
                        "roles": roles,
                    });
                    serde_json::to_string_pretty(&doc)? + "\n"
                }
            };
            if let Some(dest) = output {
                std::fs::write(&dest, rendered)?;
                let (sh, sc, share) = out.notes.seed;
                let status_str = STATUS_ANCHORS
                    .iter()
                    .map(|(name, _)| format!("{name}={}", out.notes.status_source[*name]))
                    .collect::<Vec<_>>()
                    .join(" ");
                println!(
                    "[kroma-palette] {} (L={:.3}), {} families, seed {:.0}° C {:.3} over {:.0}%, accent {}, status {}",
                    out.notes.polarity,
                    out.notes.brightness,
                    out.notes.families_count,
                    sh,
                    sc,
                    share * 100.0,
                    out.roles["accent"].to_hex(),
                    status_str
                );
            } else {
                print!("{rendered}");
            }
        }
        Command::Glass { semantic, policy, polarity, output } => {
            let pol_path = policy.or_else(|| paths.glass_policy.exists().then_some(paths.glass_policy));
            let g = compute_glass_from_files(&semantic, pol_path.as_deref(), polarity.map(Into::into))?;
            for w in &g.warnings {
                eprintln!("[kroma-glass] Warning: {w}");
            }
            let rendered = format_glass_env(&g);
            if let Some(dest) = output {
                std::fs::write(&dest, rendered)?;
                eprintln!(
                    "[kroma-glass] polarity={} mode={} lum={:.3} chroma={:.3} washi={:.2} veil={:.2} blur={}/{}x{}",
                    g.polarity, g.mode, g.luminance, g.chroma, g.washi_alpha, g.veil_alpha,
                    g.blur_variant, g.blur_size, g.blur_passes
                );
            } else {
                print!("{rendered}");
            }
        }
        Command::Preview { wallpaper, json } => {
            let doc = preview_wallpaper(&wallpaper, &paths, &cfg)?;
            if json {
                println!("{}", serde_json::to_string(&doc)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&doc)?);
            }
        }
        Command::Sync { root, jobs, background, skip_on_battery, debounce, progress, json } => {
            let root = root.unwrap_or_else(|| paths.wallpapers_dir.clone());
            let res = sync_caches(
                &root,
                &paths,
                &cfg,
                &SyncOptions {
                    progress,
                    include_palettes: true,
                    jobs,
                    background,
                    skip_on_battery,
                    debounce_secs: debounce,
                },
            )?;
            print_sync_result(&res, json)?;
        }
        Command::Library { root, action } => {
            let root = root.unwrap_or_else(|| paths.wallpapers_dir.clone());
            match action {
                LibraryAction::List { json } => {
                    let res = list_library(&root, &paths.thumbs_dir, &paths.state_dir)?;
                    if json {
                        println!("{}", serde_json::to_string(&res)?);
                    } else {
                        println!("{}", serde_json::to_string_pretty(&res)?);
                    }
                }
                LibraryAction::Thumbnails { progress, with_palettes, jobs, json } => {
                    let res = sync_caches(
                        &root,
                        &paths,
                        &cfg,
                        &SyncOptions {
                            progress,
                            include_palettes: with_palettes,
                            jobs,
                            background: true,
                            skip_on_battery: false,
                            debounce_secs: 0,
                        },
                    )?;
                    print_sync_result(&res, json)?;
                }
                LibraryAction::Sync { jobs, background, skip_on_battery, debounce, progress, json } => {
                    let res = sync_caches(
                        &root,
                        &paths,
                        &cfg,
                        &SyncOptions {
                            progress,
                            include_palettes: true,
                            jobs,
                            background,
                            skip_on_battery,
                            debounce_secs: debounce,
                        },
                    )?;
                    print_sync_result(&res, json)?;
                }
                LibraryAction::Preview { path, json } => match preview_wallpaper(&path, &paths, &cfg) {
                    Ok(doc) => println!("{}", serde_json::to_string(&doc)?),
                    Err(err) => {
                        eprintln!("{err}");
                        if json {
                            println!("{}", serde_json::json!({"complete": false, "error": err.to_string()}));
                        }
                        std::process::exit(1);
                    }
                },
                LibraryAction::Trash { path, json } => match trash_wallpaper(&path, &root, &paths) {
                    Ok(doc) => println!("{}", serde_json::to_string(&doc)?),
                    Err(err) => {
                        eprintln!("{err}");
                        if json {
                            println!("{}", serde_json::json!({"complete": false, "error": err.to_string()}));
                        }
                        std::process::exit(1);
                    }
                },
                LibraryAction::Apply { path } => {
                    apply(
                        Some(path),
                        &ApplyOptions {
                            output: None,
                            palette_only: false,
                            generate_only: false,
                            reload_only: false,
                            post_job: None,
                            backend_override: None,
                        },
                        &cfg,
                        &paths,
                    )?;
                }
                LibraryAction::Random => apply_random(&root, &cfg, &paths)?,
                LibraryAction::Restore => restore_wallpaper(&root, &cfg, &paths)?,
            }
        }
        Command::Init { force } => init_config(&paths, force)?,
        Command::Doctor => doctor(&cfg, &paths)?,
    }
    Ok(())
}

# kroma

Wallpaper-driven OKLCH semantic palette engine, Washi/Shoji surface policy generator, unified cache synchronizer, and multi-consumer theme orchestrator written in Rust.

## Features

- **OKLCH Hue-Family Extraction (`area × chroma`)**: deterministic perceptual polarity (Dark/Light), Kozo paper warmth, mineral pigment tempering (`C <= 0.135`), WCAG `>= 4.5:1` contrast guarantees, fixed-dark Tier C roles, and polarity-aware ANSI 16-color ramp.
- **Unified Cache Sync & Prune (`kroma sync`)**: parallel thumbnail (`320×180`) + palette cache pre-warming with automatic orphan pruning, CPU/I/O throttling (`nice 19` + `IOPRIO_CLASS_IDLE`), and Linux battery awareness.
- **Synchronized Multi-Consumer Engine (`kroma apply`)**: `consumers.toml` manifest, `${role}` template renderer, 7 built-in validators (`lua`, `toml`, `ini`, `css`, `kvantum`, `json`, `none`), atomic commit & full reverse-order rollback, phased transition clock (`animate`, `on-launch`, `midpoint`, detached `post`).
- **Pluggable Wallpaper Backends**: `auto`, `awww`, `swww`, `hyprpaper`, `swaybg`, `feh`, `none`.
- **Optional Extras**:
  - `extras/systemd/`: user `systemd` path unit for automatic background cache sync.
  - `extras/sddm-sync/`: zero-Python hardened `kroma-sddm-sync` binary + SDDM theme for synchronized login screens.

## Quick Install (1 command)

```bash
git clone https://github.com/devin-ph/kroma ~/src/kroma
cd ~/src/kroma
./install.sh --sync            # add --with-sddm if you use SDDM
```

### Usage

```bash
kroma apply /path/to/wallpaper.jpg   # apply wallpaper + sync all consumers
kroma sync                           # pre-warm & prune thumbs + palette cache
kroma preview /path/to/wallpaper.jpg # instant palette.json preview
kroma library random                 # pick and apply a random wallpaper
kroma doctor                         # check config, backend, tools, and cache health
```

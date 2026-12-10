#!/usr/bin/env bash
# Professional one-command installer for kroma.
# Usage: ./install.sh [--with-sddm] [--sync] [--no-systemd] [--uninstall]
set -euo pipefail

REPO=$(cd "$(dirname "$(readlink -f "$0")")" && pwd)
BIN_DIR="${XDG_BIN_HOME:-$HOME/.local/bin}"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
CFG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/kroma"

WITH_SDDM=0
RUN_SYNC=0
USE_SYSTEMD=1
UNINSTALL=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --with-sddm)  WITH_SDDM=1; shift ;;
        --sync)       RUN_SYNC=1; shift ;;
        --no-systemd) USE_SYSTEMD=0; shift ;;
        --uninstall)  UNINSTALL=1; shift ;;
        -h|--help)
            cat <<'EOF'
Usage: ./install.sh [OPTIONS]

Options:
  --with-sddm   Also install the root-owned SDDM login screen sync bridge (requires sudo)
  --sync        Pre-warm and prune thumbnail + palette caches after installing
  --no-systemd  Skip installing the optional systemd --user cache watcher
  --uninstall   Remove kroma binary and systemd --user watcher
EOF
            exit 0
            ;;
        *) echo "install.sh: unknown option '$1'" >&2; exit 2 ;;
    esac
done

info() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m[warn]\033[0m %s\n' "$*" >&2; }

if [[ $UNINSTALL -eq 1 ]]; then
    info "Uninstalling kroma..."
    if command -v systemctl >/dev/null 2>&1; then
        systemctl --user disable --now kroma-cache.path kroma-cache.service 2>/dev/null || true
    fi
    rm -f "$UNIT_DIR/kroma-cache.path" "$UNIT_DIR/kroma-cache.service"
    rm -f "$BIN_DIR/kroma"
    if [[ $WITH_SDDM -eq 1 ]]; then
        sudo "$REPO/extras/sddm-sync/install" --uninstall
    fi
    info "Done."
    exit 0
fi

if ! command -v cargo >/dev/null 2>&1; then
    echo "Error: cargo not found. Install Rust first (e.g. sudo pacman -S rust or https://rustup.rs)." >&2
    exit 1
fi

info "Building kroma & kroma-sddm-sync (release)..."
cargo build --release --manifest-path "$REPO/Cargo.toml" --workspace

info "Installing kroma -> $BIN_DIR/kroma"
install -Dm755 "$REPO/target/release/kroma" "$BIN_DIR/kroma"

if [[ ! -f "$CFG_DIR/consumers.toml" && ! -f "${XDG_CONFIG_HOME:-$HOME/.config}/wallust/consumers.toml" ]]; then
    info "Initializing starter config in $CFG_DIR"
    "$BIN_DIR/kroma" init
fi

if [[ $USE_SYSTEMD -eq 1 ]] && command -v systemctl >/dev/null 2>&1; then
    info "Installing systemd --user auto-sync watcher (kroma-cache.path)"
    mkdir -p "$UNIT_DIR"
    install -m644 "$REPO/extras/systemd/kroma-cache.path" "$UNIT_DIR/kroma-cache.path"
    install -m644 "$REPO/extras/systemd/kroma-cache.service" "$UNIT_DIR/kroma-cache.service"
    systemctl --user daemon-reload 2>/dev/null || true
    systemctl --user enable --now kroma-cache.path 2>/dev/null || warn "Could not enable kroma-cache.path (no active user systemd session)"
fi

if [[ $WITH_SDDM -eq 1 ]]; then
    info "Installing SDDM login screen sync bridge (sudo)..."
    sudo "$REPO/extras/sddm-sync/install"
fi

if [[ $RUN_SYNC -eq 1 ]]; then
    info "Synchronizing wallpaper thumbnail & palette caches..."
    "$BIN_DIR/kroma" sync
fi

info "Health check:"
"$BIN_DIR/kroma" doctor

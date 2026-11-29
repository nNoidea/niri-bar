# Changelog

User-facing release notes for `niri-bar`. Each `## X.Y.Z` section matches the `version` in `Cargo.toml` and is automatically used by `scripts/generate_changelog.py` when creating GitHub releases.

Sections use two categories (omitting whichever has no entries, and omitting internal-only README/CI/test edits):
- **New**: new features and noticeable user-facing improvements (such as lower memory usage or faster performance).
- **Maintenance**: bug fixes, dependency updates, and internal hardening.

## 0.5.7

### Maintenance
- Updated Rust dependencies, including `gtk4-layer-shell` 0.9.0, `zbus` 6.5.0, `toml` 1.2.3, and compatible transitive crates.

## 0.5.6

### New
- Adaptive error badge sizing so labels and borders stay readable without clipping on both horizontal and vertical bars.
- Stricter configuration validation warnings surfaced in `--check` and live error badges.
- Offloaded startup and icon cache warming to background threads for snappier bar launch.

### Maintenance
- Hardened core stability across clock formatting, system D-Bus reconnects, tray signal streams, Niri IPC bounds/timeouts, PulseAudio reads, monitor hot-plug reconciliation, and hot-reload teardown.
- Fixed tray mnemonic underscores, SVG UTF-8 boundary handling, executable icon caching, NetworkManager VPN fallback, off-thread battery checks, serialized brightness scrolling, and deterministic Bluetooth/monitor ordering.
- Updated `Cargo.lock` dependencies (`gdk-pixbuf`/`cairo-rs`/`gio`/`glib` 0.22.11, `zbus` 6.3.0, and compatible crates).

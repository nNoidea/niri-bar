# Changelog

User-facing release notes for `niri-bar`. Each `## X.Y.Z` section matches the `version` in `Cargo.toml` and is automatically used by `scripts/generate_changelog.py` when creating GitHub releases.

Sections use two categories (omitting whichever has no entries, and omitting internal-only README/CI/test edits):
- **New**: new features and noticeable user-facing improvements (such as lower memory usage or faster performance).
- **Maintenance**: bug fixes, dependency updates, and internal hardening.

## 0.6.5

### Maintenance
- Improved icon texture caching: served resolved icons directly from a byte-budgeted cache without re-running background disk lookups on workspace switches or button rebuilds, shared cached textures across PIDs for the same app, and kept background re-checks only for fallback icons.
- Fixed Bluetooth toggle timeouts and power-off behavior: executed `bluetoothctl` and `rfkill` directly instead of via `sh -c` so timed-out commands are actually killed without leaving orphan processes, and blocked Bluetooth via `rfkill` on power off.
- Stopped following external `StatusNotifierWatcher` instances once `niri-bar` acquires the tray watcher bus name.
- Coalesced monitor layout bursts and overlapping Niri output refreshes, and deduplicated hot-reload directory monitors when symlinked config and style files share a folder.

## 0.6.4

### New
- Smoother UI: app icon lookups for the taskbar and drag previews no longer block the interface.
- Tray items now show up when another program already provides the tray service, by registering with it as a host.
- Config hot-reload now notices edits behind symlinked `config.toml` and `style.css` files (such as dotfile setups), including re-pointed links.

### Maintenance
- Updated `zbus` (6.12.0) and `serde_json` (1.0.158) to fix 6 published security advisories. Building from source now requires Rust 1.93, which the GTK dependencies already needed.
- Fixed tray items getting lost during startup or bursts of registrations, and right-click triggering an app's middle-click action instead of opening its menu.
- Fixed volume changes resetting the left/right balance, and set the level before unmuting. Unbalanced outputs now show their loudest channel, and the volume hides when the sound server stays away.
- Fixed brightness jumping back while scrolling, and kept brightness and Bluetooth hidden until their first real reading.
- Fixed monitor scale and position changes not being picked up while running, and clock formats such as `%-S` and `%.3f` not updating every second.
- Hardened D-Bus subscriptions against an unresponsive bus, stopped Bluetooth toggle commands that time out, rotated the log file while running, kept window and tray titles out of the log, and made unknown command-line options exit with an error.

## 0.6.3

### Maintenance
- Improved monitor matching and Niri config reloads: matched Wayland connector names before geometry/EDID heuristics to disambiguate identical or overlapping monitors, and refetched Niri outputs on `ConfigLoaded` events.
- Improved icon, Bluetooth, network, tray, and volume reliability: expired negative `.desktop`/XDG icon cache hits after 30s so newly installed apps pick up icons without restarting (without rescanning on existing index hits), hid the network module until the first reading arrives and added WWAN (`gsm`/`cdma`/`ww*`) detection, reduced idle Bluetooth/network polling and Tokio blocking thread churn, subscribed to tray signals before initial fetches with burst coalescing and polite `StatusNotifierWatcher` queuing, and discarded stale volume commands queued while PulseAudio is disconnected while backing off on failed handshakes.
- Prevented logger panics on closed/broken stderr by using non-panicking writes in `src/logger.rs`.

## 0.6.2

### Maintenance
- Fixed taskbar drag-and-drop across workspaces and stacked columns by resolving per-workspace column indices and moving windows to the target workspace on both same-monitor and cross-monitor drops.

## 0.6.1

### Maintenance
- Fixed a crash when clicking modules with configured `on_click_*` shell commands by spawning them on the shared Tokio runtime instead of the GTK main thread.

## 0.6.0

### New
- Faster, more responsive UI and icon loading: offloaded icon warming, `.desktop` indexing, and sysfs/proc reads off the GTK main thread and Tokio async worker, added bounded icon caches, and switched ASAR icon extraction to a single-pass streaming parser.
- Incremental module hot-reloading: saving `config.toml` now preserves unchanged modules instead of restarting every module.
- Cleaner startup and volume controls: volume stays hidden until the first real PulseAudio reading arrives (no placeholder `50% Speaker` flash), rapid volume scroll/mute actions are coalesced, and scroll handlers are only attached to modules that support scrolling.

### Maintenance
- Unified background cancellation (`StopSignal`), shared system D-Bus connection and sleep/resume notifications, and deterministic `Drop` cleanup across modules and services.
- Hardened hot-reload, monitor, tray, and drag-and-drop stability: deferred bar teardown on reload, fixed contended monitor reconcile gating, simplified tray disconnect/retry handling, guarded layer-shell keyboard mode calls on non-layer windows, and unified drag state/cancellation with lighter cross-monitor preview widgets.
- Modularized Niri state, output matching, taskbar viewport, drag-and-drop, error badge, and shared module widget architecture.
- Updated Rust dependencies (`pin-project-lite` 0.2.19 replacing yanked 0.2.18, plus `gtk4-layer-shell` 0.9.0, `zbus` 6.5.0, and `toml` 1.2.3).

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

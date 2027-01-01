# niri-bar Architecture & Engineering Guide

This document defines the architectural invariants, module boundaries, and development playbooks for `niri-bar`. Future changes must follow these conventions rather than introducing parallel patterns.

---

## 1. Seven Core Invariants

1. **The `1 + 1 + 1` Threading Contract**
   - **GTK4 Main Thread (`glib::MainContext`):** Owns all GTK widgets, CSS providers, event controllers, and `RefCell` UI state. Never perform blocking filesystem walks, `/proc`/`/sys` reads, IPC, D-Bus calls, or image decoding on this thread. Never hold a `RefCell` borrow across GTK calls that can emit signals or close windows.
   - **Single Tokio Async Worker (`niri-bar-tokio`, `worker_threads(1)`):** Runs all async sockets (Niri IPC, PulseAudio, `zbus`), timers, and signal listeners. Never call blocking `std::fs` directly inside an `async fn`, and never `.await` `spawn_blocking` inline inside an IPC/D-Bus event stream loop.
   - **Single Tokio Blocking Slot (`niri-bar-block`, `max_blocking_threads(1)`):** Runs short, bounded disk/sysfs/icon work via `crate::runtime::spawn_blocking`. Offload work asynchronously and nudge the UI/channel on completion so event streams never stall.

2. **Pure Core, Thin GTK Shell**
   - Domain state machines, wire/config parsers, geometry/hit-testing, window filtering/sorting, and viewport math live in GTK-free functions and structs so they are deterministic and unit-testable without a display.
   - GTK widgets subscribe to channels and render snapshots; they do not own business logic or I/O.

3. **One Lifecycle & Shutdown Primitive**
   - `crate::runtime::StopSignal` (`Arc<(AtomicBool, tokio::sync::Notify)>`) is the single race-free cancellation primitive across all background tasks (`ModuleCore`, `NiriService`, `TrayService`).
   - Every background module/service implements `Drop` to call `shutdown()`, preventing leaked worker tasks or D-Bus match rules in both production and tests. (Never implement `Drop` on a `#[derive(Clone)]` wrapper holding `Arc`s like `SharedModules`—implement it on the inner module structs.)

4. **Single Source of Truth**
   - Never maintain shadow caches that can diverge from shared state (e.g., poller loops compare directly against the shared state mutex).
   - Keep coupled values in a single `Arc<Mutex<State>>` rather than split atomics/mutexes that permit torn reads.
   - Never fabricate placeholder readings on startup; represent uninitialized or absent backends explicitly (`Option` / `Absent` / `Unavailable`).
   - A single module registry in `src/modules/mod.rs` drives config validation, bar placement, and module instantiation.

5. **Bounded Everything**
   - Every in-memory cache must enforce both an entry cap and a byte budget (sharing `Arc<[u8]>` or `glib::Bytes` rather than cloning multi-MB buffers).
   - Validate and size-cap every untrusted input (D-Bus/SNI `IconName`/`IconThemePath`, Wayland `app_id`, `.desktop` files, ASAR headers, PNG IHDR dimensions) before parsing or decoding.
   - Coalesce or deduplicate rapid high-frequency events (scroll actions, drag motion, module state updates) instead of replaying every intermediate step.

6. **Consistent Hygiene**
   - Always use `log_info!`, `log_warn!`, `log_error!`, and `log_debug!` (never call `crate::logger::emit` directly outside `logger.rs`).
   - Keep visibility minimal (`private` or `pub(crate)` by default; `pub` only for true cross-module interfaces, never widened solely for unit tests).
   - Zero `unsafe` code (`unsafe_code = "forbid"`), zero `.unwrap()` / `panic!()` in production (`unwrap_used = "deny"`, `panic = "deny"`), and zero Clippy warnings.

7. **100% Hermetic, Fast, Behavioral Tests**
   - Tests must never probe live host files/apps/sockets (`NIRI_SOCKET`, `/usr/share/pixmaps`, `/usr/bin/*`, host icon themes) or reference real user app/device brand names.
   - Use `crate::util::TestTempDir`, mock Unix sockets, and synthetic IDs (`org.example.*`).
   - Avoid flaky process-wide resource assertions (`VmRSS`, OS thread counts, `gly-*` counts) under parallel test execution.

---

## 2. Module & File Responsibility Map

```text
src/
├── main.rs              # CLI flags (--version/--help/--check), single-instance check, startup wiring
├── runtime.rs           # Shared 1+1 Tokio runtime + shared StopSignal
├── dbus.rs              # Shared system zbus connection, property helpers, DbusSubscriptions, PrepareForSleep hub
├── config.rs            # AppConfig, per-section TOML fallback, validation, defaults
├── style.rs             # GTK4 CssProvider loading, validation, live reload
├── hotreload.rs         # Debounced GFileMonitor for config.toml & style.css, section-aware reload
├── monitor.rs           # ReconcileGate, GDK monitor hotplug, BarWindow lifecycle
├── bar.rs               # BarWindow layer-shell layout, taskbar capacity, section population
├── error_badge.rs       # Self-contained ErrorBadge widget & Wayland clipboard copy
├── layer_shell.rs       # Thin gtk4-layer-shell wrapper
├── logger.rs            # stderr + 0600 rotating log file + journald + panic hook
├── util.rs              # Poison-safe lock, GTK geometry helpers, process env tuning, run_gtk_test & TestTempDir
├── icon/
│   ├── mod.rs           # Narrow public API, IconRequest, path validation
│   ├── desktop.rs       # Size-capped .desktop index (built off-lock) + cached XDG theme lookup
│   ├── exe.rs           # /proc/<pid>/exe + byte-budgeted Arc<[u8]> cache (XDG-miss fallback only)
│   ├── asar.rs          # Single-pass streaming ASAR icon extractor
│   └── pixbuf.rs        # IHDR-prechecked Cairo PNG fast path, single-pass crop+scale, bounded RGBA cache
├── niri/
│   ├── mod.rs           # NiriService lifecycle & non-blocking IPC event loop
│   ├── model.rs         # Pure Niri IPC serde structs & Event enum
│   ├── state.rs         # Pure AppState event reducer + drag-safe dispatch helper
│   ├── ipc.rs           # Async Unix socket client, bounded line reader, Niri actions
│   ├── output_match.rs  # GDK-to-Niri MonitorFingerprint matching (pure matcher + thin GDK lookup)
│   ├── viewport.rs      # Pure window filtering, spatial sorting, TaskbarViewport
│   ├── taskbar.rs       # GTK TaskbarWidget rendering & reconciliation
│   └── drag/
│       ├── mod.rs       # Drag subsystem exports & unified cancel_and_cleanup_drag()
│       ├── state.rs     # Single-mutex DragController + pure geometry & drop decision math
│       └── overlay.rs   # Fullscreen layer-shell drag overlays & HiDPI cursor scaling
└── modules/
    ├── mod.rs           # Simple module registry, BarModule trait, ModuleCore, SharedModules, spawn_dbus_poller
    ├── widget.rs        # GTK ModuleWidget & hover cursor controllers
    ├── battery.rs       # UPower D-Bus + spawn_blocking sysfs fallback
    ├── bluetooth.rs     # BlueZ D-Bus + spawn_blocking rfkill + timed toggle
    ├── brightness.rs    # spawn_blocking backlight sysfs + logind SetBrightness
    ├── clock.rs         # Chrono tick + shared PrepareForSleep wakeup
    ├── memory.rs        # spawn_blocking /proc/meminfo parser & unavailable state
    ├── network.rs       # NetworkManager D-Bus + single-pass /proc & /sys fallback
    ├── spacer.rs        # Static spacer module
    ├── volume/
    │   ├── mod.rs       # Single-mutex Option<VolumeState> + coalesced PulseAudio actions
    │   └── pulse.rs     # Async PulseSession (off-worker cookie read)
    └── tray/
        ├── mod.rs       # Re-exports + test Unix socket helper
        ├── types.rs     # TrayItem, TrayMenu, ActivateRequest, TrayEvent
        ├── protocol.rs  # Zero-copy IconPixmap parser, DBusMenu & tooltip parsers
        ├── item_client.rs # Per-item SNI/DBusMenu signal tracking & tracked retry tasks
        ├── service.rs   # TrayService SNI watcher/host & session reconnect loop
        └── widget.rs    # GTK TrayWidget & popover menus
```

---

## 3. Standard Playbooks

### Adding a New Simple Bar Module
1. Define its config struct in `src/config.rs` (`#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]`, `#[serde(default)]`, `ClickActions` flattened if clickable), add it to `AppConfig`, `KNOWN`, `parse_config_table_with_warnings`, and `resources/config.default.toml`.
2. Implement the module in `src/modules/<name>.rs`:
   - Hold a `ModuleCore` and `Arc<Mutex<Option<State>>>` (no fake startup values).
   - Implement `Drop` calling `self.core.shutdown()`.
   - Run all async sockets/D-Bus on `crate::runtime::spawn`, offloading any `std::fs` reads via `crate::runtime::spawn_blocking`.
   - Implement `BarModule` (and `click_commands()` / `supports_scroll()` as needed).
3. Register the module once in `SIMPLE_MODULE_SPECS` in `src/modules/mod.rs` (including config equality check for hot-reload preservation). `config.rs` and `bar.rs` read from that registry automatically.

### Adding a D-Bus Listener or Property Query
- Reuse `crate::dbus::system_bus()` (never open ad-hoc system connections), wrap every call in `tokio::time::timeout`, and track spawned signal tasks with `crate::dbus::DbusSubscriptions`.
- For sleep/resume events, subscribe to `crate::dbus::subscribe_prepare_for_sleep()`.
- Use `crate::dbus::dbus_variant_*` helpers to unpack `zbus::Variant`.

### Adding or Updating Tests
- Use `crate::util::run_gtk_test(|| { ... })` for any test touching GTK/GDK widgets or CSS.
- Use `crate::util::TestTempDir::new("tag")` for temporary files/directories.
- Always shut down any module/service started in a test (or prefer pure unit tests on parsers/state reducers without spawning live workers).
- Keep all repo/CI/packaging integrity checks in `scripts/checks/check_*.py` rather than Rust `#[test]`s.

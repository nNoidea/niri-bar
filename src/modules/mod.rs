pub mod battery;
pub mod bluetooth;
pub mod brightness;
pub mod clock;
pub mod memory;
pub mod network;
pub mod spacer;
pub mod tray;
pub mod volume;
mod widget;

pub use widget::{enable_hover_cursor, ModuleWidget};

use gtk::Orientation;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::config::AppConfig;
use crate::dbus::DbusSubscriptions;
use crate::modules::battery::BatteryModule;
use crate::modules::bluetooth::BluetoothModule;
use crate::modules::brightness::BrightnessModule;
use crate::modules::clock::ClockModule;
use crate::modules::memory::MemoryModule;
use crate::modules::network::NetworkModule;
use crate::modules::spacer::SpacerModule;
use crate::modules::volume::VolumeModule;
use crate::runtime::StopSignal;

/// Async cancellation, wake trigger, and subscriber broadcast helper shared across modules.
struct ModuleCoreInner {
    subscribers: Mutex<Vec<ModuleSubscriber>>,
    stop: StopSignal,
    notified: AtomicBool,
    notify: tokio::sync::Notify,
}

impl Default for ModuleCoreInner {
    fn default() -> Self {
        Self {
            subscribers: Mutex::new(Vec::new()),
            stop: StopSignal::new(),
            notified: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }
}

/// Core subscription and lifecycle helper shared across modules.
#[derive(Clone, Default)]
pub struct ModuleCore(Arc<ModuleCoreInner>);

impl ModuleCore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscribe(&self, orientation: Orientation) -> async_channel::Receiver<ModuleState> {
        let (tx, rx) = async_channel::unbounded();
        crate::util::lock(&self.0.subscribers).push((tx, orientation));
        rx
    }

    pub fn broadcast(&self, f: impl Fn(Orientation) -> ModuleState) {
        let mut guard = crate::util::lock(&self.0.subscribers);
        guard.retain(|(t, orient)| {
            let state = f(*orient);
            t.try_send(state).is_ok()
        });
    }

    pub fn shutdown(&self) {
        self.0.stop.stop();
        self.0.notify.notify_waiters();
        crate::util::lock(&self.0.subscribers).clear();
    }

    pub fn notify(&self) {
        self.0.notified.store(true, Ordering::SeqCst);
        self.0.notify.notify_waiters();
    }

    pub fn is_stopped(&self) -> bool {
        self.0.stop.is_stopped()
    }

    #[cfg(test)]
    pub fn subscriber_count(&self) -> usize {
        crate::util::lock(&self.0.subscribers)
            .iter()
            .filter(|(tx, _)| !tx.is_closed())
            .count()
    }

    /// Awaits up to `dur`, returning early if `shutdown()` or `notify()` is called.
    /// Returns `(stopped, notified)`.
    pub async fn wait_or_notified_async(&self, dur: Duration) -> (bool, bool) {
        let notified_fut = self.0.notify.notified();
        tokio::pin!(notified_fut);
        notified_fut.as_mut().enable();

        let is_stopped = self.0.stop.is_stopped();
        let is_notified = self.0.notified.swap(false, Ordering::SeqCst);
        if is_stopped || is_notified {
            return (is_stopped, is_notified);
        }

        tokio::select! {
            () = self.0.stop.wait() => {}
            _ = tokio::time::timeout(dur, notified_fut) => {}
        }
        (self.0.stop.is_stopped(), self.0.notified.swap(false, Ordering::SeqCst))
    }

    pub async fn wait_timeout_async(&self, dur: Duration) -> bool {
        self.wait_or_notified_async(dur).await.0
    }

    /// Resolves only when `shutdown()` has been called; ignores `notify()`.
    pub async fn wait_stopped(&self) {
        self.0.stop.wait().await;
    }
}

pub struct DbusPollSpec<S> {
    pub tag: &'static str,
    pub base_interval: Duration,
    pub max_interval: Duration,
    pub fast_poll: Option<Arc<AtomicBool>>,
    pub degraded_msg: &'static str,
    pub degraded_is_warn: bool,
    pub is_transitional: fn(&S) -> bool,
}

/// Shared worker loop for D-Bus-triggered poll modules (`bluetooth`, `network`, `battery`).
/// Renews D-Bus subscriptions periodically, backs off while unhealthy, and broadcasts on change.
pub fn spawn_dbus_poller<S, Fut>(
    core: ModuleCore,
    last: Arc<Mutex<S>>,
    spec: DbusPollSpec<S>,
    triggers: impl Fn(&ModuleCore) -> Vec<tokio::task::JoinHandle<()>> + Send + 'static,
    poll_fn: impl Fn() -> Fut + Send + 'static,
    format_fn: impl Fn(&S, Orientation) -> ModuleState + Send + 'static,
) where
    S: PartialEq + Clone + Send + 'static,
    Fut: std::future::Future<Output = (S, bool)> + Send,
{
    crate::runtime::spawn(async move {
        if core.is_stopped() {
            return;
        }
        let mut force_broadcast = false;
        let mut fast_poll_ticks: usize = 0;
        let mut fail_streak: u32 = 0;
        let mut degraded_warned = false;
        let mut _live_subs = DbusSubscriptions::new(triggers(&core));
        let mut last_renew = std::time::Instant::now();
        let mut first_pass = true;

        loop {
            if first_pass {
                first_pass = false;
            } else {
                let wait = if fast_poll_ticks > 0 {
                    fast_poll_ticks -= 1;
                    Duration::from_millis(100)
                } else {
                    poll_backoff(spec.base_interval, fail_streak, spec.max_interval)
                };
                let (stopped, notified) = core.wait_or_notified_async(wait).await;
                if stopped {
                    break;
                }
                if notified && spec.fast_poll.as_ref().is_some_and(|f| f.swap(false, Ordering::SeqCst)) {
                    fast_poll_ticks = 40;
                    force_broadcast = true;
                }
            }

            let (current_state, healthy) = tokio::select! {
                biased;
                () = core.wait_stopped() => break,
                res = poll_fn() => res,
            };
            if core.is_stopped() {
                break;
            }
            if healthy {
                if fail_streak > 0 {
                    log_info!(spec.tag, "Backend recovered");
                }
                fail_streak = 0;
                degraded_warned = false;
            } else {
                fail_streak = fail_streak.saturating_add(1);
                if !degraded_warned {
                    degraded_warned = true;
                    if spec.degraded_is_warn {
                        log_warn!(spec.tag, "{}", spec.degraded_msg);
                    } else {
                        log_info!(spec.tag, "{}", spec.degraded_msg);
                    }
                }
            }

            let changed = {
                let mut guard = crate::util::lock(&last);
                if force_broadcast || *guard != current_state {
                    *guard = current_state.clone();
                    force_broadcast = false;
                    true
                } else {
                    false
                }
            };
            if changed {
                core.broadcast(|orient| format_fn(&current_state, orient));
            }

            if (spec.is_transitional)(&current_state) && fast_poll_ticks == 0 {
                fast_poll_ticks = 20;
            }

            if should_renew_subscriptions(last_renew.elapsed(), fail_streak) {
                _live_subs = DbusSubscriptions::new(triggers(&core));
                last_renew = std::time::Instant::now();
            }
        }
    });
}

struct SimpleModuleSpec {
    name: &'static str,
    build: fn(&AppConfig) -> Arc<dyn BarModule>,
}

const SIMPLE_MODULE_SPECS: &[SimpleModuleSpec] = &[
    SimpleModuleSpec {
        name: "volume",
        build: |c| Arc::new(VolumeModule::new(c.volume.clone())),
    },
    SimpleModuleSpec {
        name: "bluetooth",
        build: |c| Arc::new(BluetoothModule::new(c.bluetooth.clone())),
    },
    SimpleModuleSpec {
        name: "network",
        build: |c| Arc::new(NetworkModule::new(c.network.clone())),
    },
    SimpleModuleSpec {
        name: "memory",
        build: |c| Arc::new(MemoryModule::new(c.memory.clone())),
    },
    SimpleModuleSpec {
        name: "brightness",
        build: |c| Arc::new(BrightnessModule::new(c.brightness.clone())),
    },
    SimpleModuleSpec {
        name: "battery",
        build: |c| Arc::new(BatteryModule::new(c.battery.clone())),
    },
    SimpleModuleSpec {
        name: "clock",
        build: |c| Arc::new(ClockModule::new(c.clock.clone())),
    },
    SimpleModuleSpec {
        name: "spacer",
        build: |c| Arc::new(SpacerModule::new(c.spacer.clone())),
    },
];

pub fn is_known_simple_module(name: &str) -> bool {
    SIMPLE_MODULE_SPECS.iter().any(|s| s.name == name)
}

#[derive(Clone)]
pub struct SharedModules {
    modules: Vec<(&'static str, Arc<dyn BarModule>)>,
}

impl SharedModules {
    pub fn new(config: &AppConfig) -> Self {
        let modules = SIMPLE_MODULE_SPECS
            .iter()
            .filter(|spec| config.modules.contains_module(spec.name))
            .map(|spec| (spec.name, (spec.build)(config)))
            .collect();
        Self { modules }
    }

    /// Incrementally reconcile module instances against `config`, keeping unchanged
    /// enabled modules alive (so active D-Bus/PulseAudio sessions stay intact)
    /// and shutting down removed or reconfigured ones.
    pub fn reload(&mut self, config: &AppConfig) {
        let mut old_by_name: std::collections::HashMap<&'static str, Arc<dyn BarModule>> =
            std::mem::take(&mut self.modules).into_iter().collect();
        let mut next = Vec::new();
        for spec in SIMPLE_MODULE_SPECS {
            if !config.modules.contains_module(spec.name) {
                if let Some(m) = old_by_name.remove(spec.name) {
                    m.shutdown();
                }
                continue;
            }
            match old_by_name.remove(spec.name) {
                Some(existing) if existing.config_matches(config) => {
                    next.push((spec.name, existing));
                }
                Some(replaced) => {
                    replaced.shutdown();
                    next.push((spec.name, (spec.build)(config)));
                }
                None => {
                    next.push((spec.name, (spec.build)(config)));
                }
            }
        }
        self.modules = next;
    }

    #[cfg(test)]
    pub fn shutdown(&self) {
        for (_, m) in &self.modules {
            m.shutdown();
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn BarModule>> {
        self.modules
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, m)| Arc::clone(m))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

pub enum ScrollDirection {
    Up,
    Down,
}

#[derive(Clone, Debug, Default)]
pub struct ModuleState {
    pub text: Option<String>,
    pub tooltip: Option<String>,
    pub css_classes: Vec<String>,
}

pub type ModuleSubscriber = (async_channel::Sender<ModuleState>, Orientation);

pub trait BarModule: Send + Sync + 'static {
    fn name(&self) -> &'static str;
    fn current_state(&self, orientation: Orientation) -> ModuleState;
    fn core(&self) -> &ModuleCore;
    fn config_matches(&self, _cfg: &AppConfig) -> bool {
        false
    }
    fn supports_scroll(&self) -> bool {
        false
    }

    fn subscribe(&self, orientation: Orientation) -> async_channel::Receiver<ModuleState> {
        self.core().subscribe(orientation)
    }

    fn shutdown(&self) {
        self.core().shutdown();
    }

    #[cfg(test)]
    fn is_stopped(&self) -> bool {
        self.core().is_stopped()
    }
    /// Click commands for (left, right, middle). Simple modules implement only
    /// this; `handle_click` / `is_clickable` below provide the shared behavior.
    fn click_commands(&self) -> (Option<&str>, Option<&str>, Option<&str>) {
        (None, None, None)
    }
    fn handle_click(&self, button: MouseButton) {
        let _ = run_click_command(self.click_commands(), button);
    }
    fn handle_scroll(&self, _direction: ScrollDirection) {}
    fn is_clickable(&self) -> bool {
        let (left, right, middle) = self.click_commands();
        [left, right, middle]
            .iter()
            .any(|c| c.map(|s| !s.trim().is_empty()).unwrap_or(false))
    }
}

fn resolve_helper_with(name: &str, env_override: Option<&str>, candidate_exists: impl Fn(&str) -> bool) -> String {
    if let Some(p) = env_override.map(str::trim).filter(|p| !p.is_empty()) {
        return p.to_string();
    }
    for candidate in [format!("/usr/bin/{name}"), format!("/bin/{name}")] {
        if candidate_exists(&candidate) {
            return candidate;
        }
    }
    name.to_string()
}

/// Resolve a helper binary to an absolute path, avoiding `PATH` hijack.
///
/// Checks `NIRI_BAR_<NAME>` override first (uppercase), then
/// `/usr/bin/<name>` and `/bin/<name>`. Falls back to the bare name so
/// error messages still name the missing binary.
pub fn resolve_helper(name: &str) -> String {
    let env_key = format!("NIRI_BAR_{}", name.to_uppercase().replace('-', "_"));
    let env_val = std::env::var(&env_key).ok();
    resolve_helper_with(name, env_val.as_deref(), |p| std::path::Path::new(p).exists())
}

/// Idle cadence for a failing poll worker: `base, 2*base, 4*base…` capped
/// at `max`. Pure so the schedule is unit-testable without threads.
/// Triggered reads (user just clicked) and transitional states bypass this
/// and stay fast — backoff only slows unattended polling while the backend
/// is unhealthy.
pub fn poll_backoff(base: std::time::Duration, fail_streak: u32, max: std::time::Duration) -> std::time::Duration {
    let scaled = base.saturating_mul(1u32 << fail_streak.min(5));
    scaled.min(max)
}

/// Whether D-Bus signal match rules should be renewed on this poll tick.
pub fn should_renew_subscriptions(elapsed: Duration, fail_streak: u32) -> bool {
    elapsed >= Duration::from_secs(300) || fail_streak == 3
}

/// Run a single executable directly (no `sh -c` wrapper) to completion.
/// Dropping the future (e.g. on timeout) sends SIGKILL directly to the binary,
/// so no grandchild process can be orphaned behind a dead shell.
pub(crate) async fn run_program_async(program: &str, args: &[&str]) {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return;
    }
    let mut command = tokio::process::Command::new(trimmed);
    command.args(args).kill_on_drop(true);
    crate::util::sanitize_child_command(&mut command);
    match command.spawn() {
        Ok(mut child) => match child.wait().await {
            Ok(status) if status.success() => {}
            Ok(status) => {
                log_warn!("modules", "command exited with {status}: {trimmed} {}", args.join(" "));
            }
            Err(e) => {
                log_warn!("modules", "failed waiting on command '{trimmed}': {e}");
            }
        },
        Err(e) => {
            log_warn!("modules", "failed to spawn command '{trimmed}': {e}");
        }
    }
}

/// Spawn a user-configured shell command detached in the background.
///
/// `sh -c` is kept intentionally: `on_click_*` values commonly use shell
/// features (`&&`, `||`, pipes, `~`, env vars). Callers must only pass
/// strings from the user's own config file, never unsanitized D-Bus / IPC
/// data. Spawning runs on the shared Tokio runtime (`crate::runtime::spawn`)
/// so Tokio's reactor is active (required by `tokio::process::Command::spawn`
/// on pidfd kernels) and fork/exec stays off the GTK main thread; dropping
/// `tokio::process::Child` registers it with Tokio's orphan reaper without
/// holding an async task alive for the child's entire lifetime.
pub fn spawn_command(cmd: &str) {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return;
    }
    let cmd_owned = trimmed.to_string();
    crate::runtime::spawn(async move {
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", &cmd_owned])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        crate::util::sanitize_child_command(&mut command);
        if let Err(e) = command.spawn() {
            log_warn!("modules", "failed to spawn command '{cmd_owned}': {e}");
        }
    });
}

pub(crate) fn run_click_command(
    (left, right, middle): (Option<&str>, Option<&str>, Option<&str>),
    button: MouseButton,
) -> bool {
    let cmd = match button {
        MouseButton::Left => left,
        MouseButton::Right => right,
        MouseButton::Middle => middle,
    };
    if let Some(c) = cmd.map(str::trim).filter(|c| !c.is_empty()) {
        spawn_command(c);
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_helper_absolute_or_fallback() {
        assert_eq!(
            resolve_helper_with("example-tool", Some("/opt/bin/example-tool"), |_| false),
            "/opt/bin/example-tool"
        );
        assert_eq!(
            resolve_helper_with("example-tool", Some("   "), |p| p == "/usr/bin/example-tool"),
            "/usr/bin/example-tool"
        );
        assert_eq!(
            resolve_helper_with("example-tool", None, |p| p == "/bin/example-tool"),
            "/bin/example-tool"
        );
        assert_eq!(resolve_helper_with("example-tool", None, |_| false), "example-tool");
    }

    #[test]
    fn test_timed_out_program_is_killed_directly() {
        let dir = crate::util::TestTempDir::new("program-timeout");
        let step1_flag = dir.join("step1");
        let pid_file = dir.join("pid");
        let hang_script = format!("echo $$ > '{}'; exec sleep 30", pid_file.display());

        crate::runtime::handle().block_on(async {
            let run = tokio::time::timeout(Duration::from_millis(500), async {
                run_program_async("touch", &[step1_flag.to_str().unwrap()]).await;
                run_program_async("sh", &["-c", &hang_script]).await;
            })
            .await;
            assert!(run.is_err(), "step2 must still be running at the timeout");
            assert!(step1_flag.exists(), "step1 must have completed before step2 hung");
            let pid = std::fs::read_to_string(&pid_file).expect("step2 must have started");
            let stat = format!("/proc/{}/stat", pid.trim());
            // Gone, or dead and waiting to be reaped.
            let dead = || std::fs::read_to_string(&stat).map_or(true, |s| s.contains(") Z "));
            for _ in 0..100 {
                if dead() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("the timed-out command is still running");
        });
    }

    #[test]
    fn test_shared_modules_shutdown_signals_all() {
        let cfg = AppConfig::default();
        let shared = SharedModules::new(&cfg);

        for spec in SIMPLE_MODULE_SPECS {
            let m = shared
                .get(spec.name)
                .expect("default config must enable all simple modules");
            assert!(!m.is_stopped(), "{} should start active", spec.name);
        }

        shared.shutdown();

        for spec in SIMPLE_MODULE_SPECS {
            let m = shared.get(spec.name).expect("module must still be registered");
            assert!(m.is_stopped(), "{} must be stopped after shutdown", spec.name);
        }
    }

    #[test]
    fn test_shared_modules_reload_reuses_unchanged_and_stops_changed_or_disabled() {
        let mut cfg = AppConfig::default();
        let mut shared = SharedModules::new(&cfg);

        let clock_before = shared.get("clock").unwrap();
        let memory_before = shared.get("memory").unwrap();
        let spacer_before = shared.get("spacer").unwrap();

        // Change clock format and remove spacer from start modules; keep memory unchanged.
        cfg.clock.format_vertical = "%H:%M:%S".into();
        cfg.modules.start = Some(vec!["taskbar".into()]);
        shared.reload(&cfg);

        let memory_after = shared.get("memory").expect("memory remains enabled");
        assert!(
            Arc::ptr_eq(&memory_before, &memory_after),
            "Unchanged enabled module must keep exact same Arc instance across reload"
        );
        assert!(!memory_after.is_stopped());

        let clock_after = shared.get("clock").expect("clock remains enabled with new config");
        assert!(!Arc::ptr_eq(&clock_before, &clock_after));
        assert!(clock_before.is_stopped(), "Replaced module must be stopped");
        assert!(!clock_after.is_stopped());

        assert!(shared.get("spacer").is_none(), "Removed module must be dropped");
        assert!(spacer_before.is_stopped(), "Removed module must be stopped");

        shared.shutdown();
    }

    #[test]
    fn test_module_core_subscribe_broadcast_shutdown() {
        let core = ModuleCore::new();
        assert!(!core.is_stopped());

        let rx = core.subscribe(Orientation::Vertical);
        core.broadcast(|_| ModuleState {
            text: Some("core_test".to_string()),
            tooltip: None,
            css_classes: Vec::new(),
        });

        let msg = rx.try_recv().expect("broadcast delivers message");
        assert_eq!(msg.text.as_deref(), Some("core_test"));

        core.shutdown();
        assert!(core.is_stopped());
        assert!(crate::runtime::handle().block_on(core.wait_timeout_async(Duration::from_millis(50))));
    }

    #[test]
    fn test_shared_modules_get() {
        let cfg = AppConfig::default();
        let shared = SharedModules::new(&cfg);
        assert_eq!(shared.get("volume").unwrap().name(), "volume");
        assert_eq!(shared.get("bluetooth").unwrap().name(), "bluetooth");
        assert_eq!(shared.get("network").unwrap().name(), "network");
        assert_eq!(shared.get("memory").unwrap().name(), "memory");
        assert_eq!(shared.get("brightness").unwrap().name(), "brightness");
        assert_eq!(shared.get("battery").unwrap().name(), "battery");
        assert_eq!(shared.get("clock").unwrap().name(), "clock");
        assert_eq!(shared.get("spacer").unwrap().name(), "spacer");
        assert!(shared.get("nonexistent").is_none());
        shared.shutdown();
    }

    #[test]
    fn test_is_known_simple_module() {
        for name in [
            "volume",
            "bluetooth",
            "network",
            "memory",
            "brightness",
            "battery",
            "clock",
            "spacer",
        ] {
            assert!(is_known_simple_module(name), "{name} should be known");
        }
        for name in ["taskbar", "tray", "", "unknown", "volumne"] {
            assert!(!is_known_simple_module(name), "{name} should not be known");
        }
    }

    #[test]
    fn test_shared_modules_skips_unconfigured_modules() {
        let mut cfg = AppConfig::default();
        cfg.modules.start = Some(vec!["taskbar".into()]);
        cfg.modules.end = Some(vec!["clock".into()]);
        let shared = SharedModules::new(&cfg);
        assert!(shared.get("clock").is_some());
        assert!(shared.get("volume").is_none());
        assert!(shared.get("memory").is_none());
        assert!(shared.get("bluetooth").is_none());
        shared.shutdown();
    }

    #[test]
    fn test_module_core_wait_stopped_ignores_notify() {
        let core = ModuleCore::new();
        let core_w = core.clone();
        let handle = crate::runtime::spawn(async move {
            core_w.wait_stopped().await;
            true
        });
        std::thread::sleep(Duration::from_millis(20));
        core.notify();
        std::thread::sleep(Duration::from_millis(20));
        assert!(!handle.is_finished(), "notify() must not unblock wait_stopped()");
        core.shutdown();
        let res = crate::runtime::handle().block_on(handle).expect("task must complete");
        assert!(res);
    }

    #[test]
    fn test_should_renew_subscriptions_does_not_churn_past_streak_three() {
        assert!(!should_renew_subscriptions(Duration::from_secs(10), 0));
        assert!(!should_renew_subscriptions(Duration::from_secs(10), 2));
        assert!(should_renew_subscriptions(Duration::from_secs(10), 3));
        assert!(
            !should_renew_subscriptions(Duration::from_secs(10), 4),
            "Must not re-create D-Bus subscriptions on every tick while backend stays absent"
        );
        assert!(should_renew_subscriptions(Duration::from_secs(300), 10));
    }

    #[test]
    fn test_dbus_poller_does_not_fast_poll_on_plain_notify() {
        use std::sync::atomic::AtomicUsize;

        let core = ModuleCore::new();
        let last = Arc::new(Mutex::new(0u32));
        let polls = Arc::new(AtomicUsize::new(0));
        let polls_w = Arc::clone(&polls);
        let fast_poll = Arc::new(AtomicBool::new(false));

        spawn_dbus_poller(
            core.clone(),
            last,
            DbusPollSpec {
                tag: "test",
                base_interval: Duration::from_secs(60),
                max_interval: Duration::from_secs(60),
                fast_poll: Some(fast_poll),
                degraded_msg: "degraded",
                degraded_is_warn: false,
                is_transitional: |_| false,
            },
            |_| Vec::new(),
            move || {
                let p = Arc::clone(&polls_w);
                async move {
                    p.fetch_add(1, Ordering::SeqCst);
                    (1u32, true)
                }
            },
            |_, _| ModuleState::default(),
        );

        crate::runtime::handle().block_on(async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            core.notify();
            tokio::time::sleep(Duration::from_millis(350)).await;
        });
        let count = polls.load(Ordering::SeqCst);
        core.shutdown();
        assert!(
            count <= 2,
            "Plain D-Bus signal notify() must not trigger a 100ms fast-poll storm (got {count} polls)"
        );
    }

    #[test]
    fn test_dbus_poller_fast_polls_on_notify_fast() {
        use std::sync::atomic::AtomicUsize;

        let core = ModuleCore::new();
        let last = Arc::new(Mutex::new(0u32));
        let polls = Arc::new(AtomicUsize::new(0));
        let polls_w = Arc::clone(&polls);
        let fast_poll = Arc::new(AtomicBool::new(false));

        spawn_dbus_poller(
            core.clone(),
            last,
            DbusPollSpec {
                tag: "test",
                base_interval: Duration::from_secs(60),
                max_interval: Duration::from_secs(60),
                fast_poll: Some(Arc::clone(&fast_poll)),
                degraded_msg: "degraded",
                degraded_is_warn: false,
                is_transitional: |_| false,
            },
            |_| Vec::new(),
            move || {
                let p = Arc::clone(&polls_w);
                async move {
                    p.fetch_add(1, Ordering::SeqCst);
                    (1u32, true)
                }
            },
            |_, _| ModuleState::default(),
        );

        crate::runtime::handle().block_on(async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            fast_poll.store(true, Ordering::SeqCst);
            core.notify();
            for _ in 0..30 {
                if polls.load(Ordering::SeqCst) >= 4 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let count = polls.load(Ordering::SeqCst);
        core.shutdown();
        assert!(
            count >= 4,
            "Explicit fast_poll flag + notify() must trigger 100ms fast-poll burst (got {count} polls)"
        );
    }

    #[test]
    fn test_dbus_poller_recovers_from_external_last_mutation_on_plain_notify() {
        let core = ModuleCore::new();
        let last = Arc::new(Mutex::new(0u32));
        let last_w = Arc::clone(&last);
        let rx = core.subscribe(Orientation::Vertical);

        spawn_dbus_poller(
            core.clone(),
            last,
            DbusPollSpec {
                tag: "test",
                base_interval: Duration::from_secs(60),
                max_interval: Duration::from_secs(60),
                fast_poll: None,
                degraded_msg: "degraded",
                degraded_is_warn: false,
                is_transitional: |_| false,
            },
            |_| Vec::new(),
            move || async { (1u32, true) },
            |v, _| ModuleState {
                text: Some(v.to_string()),
                ..Default::default()
            },
        );

        crate::runtime::handle().block_on(async {
            let first = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
            assert!(first.is_ok(), "initial poll must broadcast");

            // Simulate optimistic UI update (e.g., Bluetooth Loading) while backend remains 1
            *crate::util::lock(&last_w) = 99;
            core.notify();

            let recovered = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
            assert_eq!(
                recovered.ok().and_then(|r| r.ok()).and_then(|s| s.text).as_deref(),
                Some("1"),
                "Poller must compare against shared `last` and broadcast recovery from optimistic mutation"
            );
        });
        assert_eq!(*crate::util::lock(&last_w), 1);
        core.shutdown();
    }

    #[test]
    fn test_spawn_command_from_non_tokio_thread_runs_without_panic() {
        spawn_command("");
        spawn_command("   ");

        let dir = crate::util::TestTempDir::new("spawn_cmd");
        let marker = dir.join("ok");
        spawn_command(&format!("printf ok > '{}'", marker.display()));

        let mut observed = None;
        for _ in 0..200 {
            if let Ok(content) = std::fs::read_to_string(&marker) {
                if content == "ok" {
                    observed = Some(content);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            observed.as_deref(),
            Some("ok"),
            "spawn_command must execute shell command"
        );
    }

    #[test]
    fn test_clock_click_command_from_gtk_thread_runs_without_panic() {
        let dir = crate::util::TestTempDir::new("clock_click");
        let marker = dir.join("clicked");
        let mut config = crate::config::ClockConfig::default();
        config.click.on_click_left = Some(format!("printf clicked > '{}'", marker.display()));

        let clock = Arc::new(ClockModule::new(config));
        let clock_gtk = Arc::clone(&clock);
        crate::util::run_gtk_test(move || {
            clock_gtk.handle_click(MouseButton::Left);
        });

        let mut observed = None;
        for _ in 0..200 {
            if let Ok(content) = std::fs::read_to_string(&marker) {
                if content == "clicked" {
                    observed = Some(content);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        clock.shutdown();
        assert_eq!(
            observed.as_deref(),
            Some("clicked"),
            "Clock click command on GTK thread must execute without panicking"
        );
    }
}

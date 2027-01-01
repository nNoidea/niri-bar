use gdk::prelude::*;
use gtk::prelude::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use crate::bar::BarWindow;
use crate::config::AppConfig;
use crate::hotreload::{refresh_error_badges, ActiveError};
use crate::modules::tray::TrayService;
use crate::modules::SharedModules;
use crate::niri::NiriService;

const GATE_IDLE: u8 = 0;
const GATE_QUEUED: u8 = 1;
const GATE_RUNNING: u8 = 2;
const GATE_RUNNING_RERUN: u8 = 3;

/// Single-threaded coalescing gate for monitor reconcile scheduling.
///
/// Signals arriving while idle-queued coalesce into one run; signals arriving
/// re-entrantly during `reconcile_monitors` schedule one follow-up pass. Uses
/// `Cell<u8>` so it can never fail a borrow or wedge stuck.
#[derive(Clone, Default)]
pub struct ReconcileGate(Rc<Cell<u8>>);

impl ReconcileGate {
    pub fn try_schedule(&self) -> bool {
        match self.0.get() {
            GATE_IDLE => {
                self.0.set(GATE_QUEUED);
                true
            }
            GATE_RUNNING => {
                self.0.set(GATE_RUNNING_RERUN);
                false
            }
            _ => false,
        }
    }

    pub fn begin_run(&self) {
        self.0.set(GATE_RUNNING);
    }

    pub fn finish_run(&self) -> bool {
        if self.0.get() == GATE_RUNNING_RERUN {
            self.0.set(GATE_QUEUED);
            true
        } else {
            self.0.set(GATE_IDLE);
            false
        }
    }
}

#[derive(Clone)]
pub struct ReconcileCtx {
    pub display: gdk::Display,
    pub bars: Rc<RefCell<Vec<BarWindow>>>,
    pub config: Rc<RefCell<AppConfig>>,
    pub niri: Arc<NiriService>,
    pub tray_service: Rc<RefCell<Option<Arc<TrayService>>>>,
    pub modules: Rc<RefCell<SharedModules>>,
    pub gate: ReconcileGate,
    pub active_error: Rc<RefCell<ActiveError>>,
}

/// Starts or stops the tray service lazily according to `[modules]` config.
pub fn sync_tray_service(slot: &Rc<RefCell<Option<Arc<TrayService>>>>, config: &AppConfig) {
    sync_tray_service_with(slot, config, &mut || Arc::new(TrayService::new()));
}

fn sync_tray_service_with<F: FnMut() -> Arc<TrayService>>(
    slot: &Rc<RefCell<Option<Arc<TrayService>>>>,
    config: &AppConfig,
    make_service: &mut F,
) {
    let Ok(mut guard) = slot.try_borrow_mut() else {
        log_warn!("monitor", "Skipping tray service sync: slot borrowed");
        return;
    };
    let enabled = config.modules.contains_module("tray");
    match (enabled, &mut *guard) {
        (true, None) => *guard = Some(make_service()),
        (false, Some(svc)) => {
            svc.shutdown();
            *guard = None;
        }
        _ => {}
    }
}

/// Enumerate all `gdk::Monitor` instances currently known to `display`.
pub fn display_monitors(display: &gdk::Display) -> Vec<gdk::Monitor> {
    let list = display.monitors();
    (0..list.n_items())
        .filter_map(|i| list.item(i).and_then(|obj| obj.downcast::<gdk::Monitor>().ok()))
        .collect()
}

pub fn reconcile_monitors(
    display: &gdk::Display,
    bars: &Rc<RefCell<Vec<BarWindow>>>,
    config: &AppConfig,
    niri: &Arc<NiriService>,
    tray_service: Option<&Arc<TrayService>>,
    modules: &SharedModules,
) -> bool {
    // NOTE: no blocking IPC fetches here. `NiriService` owns outputs/workspaces
    // freshness on its background thread (event stream + refetch on
    // GDK monitor signals, without holding the state lock). Fetching synchronously would
    // stall the GTK main thread on Unix-socket round-trips per hotplug/wakeup.
    // 1. Discover all currently valid GDK monitors
    let all_monitors = display_monitors(display);
    let n_monitors = all_monitors.len();
    let mut current_monitors: Vec<gdk::Monitor> = Vec::new();
    let mut has_unready_monitors = false;
    for (i, monitor) in all_monitors.into_iter().enumerate() {
        if monitor.geometry().width() > 0 {
            current_monitors.push(monitor);
        } else {
            has_unready_monitors = true;
            log_warn!(
                "monitor",
                "Monitor {} has zero geometry (not yet configured by compositor), will retry [model: {:?}, manuf: {:?}]",
                i,
                monitor.model(),
                monitor.manufacturer()
            );
        }
    }

    log_info!(
        "monitor",
        "Reconciling displays: {} valid monitor(s) detected (GDK count: {}{})",
        current_monitors.len(),
        n_monitors,
        if has_unready_monitors { ", has unready" } else { "" }
    );

    // 2. Remove bars for monitors that are no longer valid or connected
    let mut to_destroy = Vec::new();
    match bars.try_borrow_mut() {
        Ok(mut list) => {
            list.retain(|b| {
                let still_valid = current_monitors.contains(&b.monitor);
                if !still_valid {
                    log_info!(
                        "monitor",
                        "Destroying bar for disconnected monitor (detected output: {:?})",
                        b.detected_output
                    );
                    to_destroy.push(b.window.clone());
                    false
                } else {
                    true
                }
            });
        }
        Err(e) => {
            log_warn!("monitor", "Skipping reconcile: bars borrow failed: {e}");
            return false;
        }
    }

    if !to_destroy.is_empty() {
        crate::niri::drag::cancel_and_cleanup_drag(&niri.drag, None);
    }
    for win in to_destroy {
        // Deferred safe teardown: `close()` via idle so we don't tear down
        // inside the reconcile borrow. Main thread by construction.
        glib::idle_add_local_once(move || {
            win.close();
        });
    }

    // 3. Create new bars for newly attached monitors (constructed WITHOUT holding a RefCell lock)
    let existing_monitors: Vec<gdk::Monitor> = match bars.try_borrow() {
        Ok(list) => list.iter().map(|b| b.monitor.clone()).collect(),
        Err(e) => {
            log_warn!(
                "monitor",
                "Skipping reconcile: bars borrow failed during hotplug check: {e}"
            );
            return false;
        }
    };
    let mut new_bars = Vec::new();
    for monitor in current_monitors {
        if !existing_monitors.contains(&monitor) {
            let geom = monitor.geometry();
            log_info!(
                "monitor",
                "Spawning new BarWindow for monitor: {}x{} at ({},{}) [model: {:?}, manuf: {:?}]",
                geom.width(),
                geom.height(),
                geom.x(),
                geom.y(),
                monitor.model(),
                monitor.manufacturer()
            );
            new_bars.push(BarWindow::new(monitor, config, niri, tray_service, modules));
        }
    }

    if !new_bars.is_empty() {
        crate::niri::drag::cancel_and_cleanup_drag(&niri.drag, None);
    }

    // 4. Update existing bars first, then attach new bars (which already reconciled in BarWindow::new)
    match bars.try_borrow_mut() {
        Ok(mut list) => {
            for b in list.iter_mut() {
                b.update(niri, config);
            }
            list.extend(new_bars);
            true
        }
        Err(e) => {
            log_warn!("monitor", "Failed to attach new bars; closing and rescheduling: {e}");
            for b in new_bars {
                b.window.set_visible(false);
                glib::idle_add_local_once(move || {
                    b.window.close();
                });
            }
            false
        }
    }
}

pub fn do_reconcile(ctx: &ReconcileCtx) {
    ctx.gate.begin_run();
    let (cfg, mods, tray, err) = match (
        ctx.config.try_borrow(),
        ctx.modules.try_borrow(),
        ctx.tray_service.try_borrow(),
        ctx.active_error.try_borrow(),
    ) {
        (Ok(cfg), Ok(mods), Ok(tray), Ok(err)) => (cfg.clone(), mods.clone(), tray.clone(), err.clone()),
        _ => {
            log_warn!("monitor", "Reconcile contended; rescheduling");
            let _ = ctx.gate.finish_run();
            let next = ctx.clone();
            glib::idle_add_local_once(move || {
                do_reconcile(&next);
            });
            return;
        }
    };
    if !reconcile_monitors(&ctx.display, &ctx.bars, &cfg, &ctx.niri, tray.as_ref(), &mods) {
        let _ = ctx.gate.try_schedule();
    }

    if !err.is_empty() {
        refresh_error_badges(&ctx.bars, &err);
    }

    if ctx.gate.finish_run() {
        log_info!("monitor", "Re-running reconcile (signals arrived during previous run)");
        let next = ctx.clone();
        glib::idle_add_local_once(move || {
            do_reconcile(&next);
        });
    }
}

pub fn make_reconcile_scheduler(ctx: &ReconcileCtx) -> Rc<dyn Fn()> {
    let ctx = ctx.clone();
    Rc::new(move || {
        if !ctx.gate.try_schedule() {
            log_info!("monitor", "Reconcile already queued or in progress; coalescing request");
            return;
        }
        let next = ctx.clone();
        glib::idle_add_local_once(move || {
            do_reconcile(&next);
        });
    })
}

/// Wire GDK monitor hotplug and layout signals (added, removed, moved, resized, rescaled) and systemd-logind `PrepareForSleep` resume reconciliation.
pub fn connect_monitor_and_sleep_signals(
    display: &gdk::Display,
    niri: &Arc<NiriService>,
    schedule_reconcile: &Rc<dyn Fn()>,
) {
    // System Sleep & Wakeup Listener (shared logind DBus hub)
    {
        let mut sleep_rx = crate::dbus::subscribe_prepare_for_sleep();
        let sched_wake = Rc::clone(schedule_reconcile);
        let niri_wake = Arc::clone(niri);
        glib::MainContext::default().spawn_local(async move {
            loop {
                match sleep_rx.recv().await {
                    Ok(true) => {
                        log_info!("power", "System is entering sleep / suspend...");
                    }
                    Ok(false) => {
                        log_info!("power", "System resumed from sleep / wake up! Reconciling displays...");
                        niri_wake.refresh_outputs_async();
                        sched_wake();
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        log_info!("power", "System resumed from sleep / wake up! Reconciling displays...");
                        niri_wake.refresh_outputs_async();
                        sched_wake();
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    // Monitor hotplug signals via GDK4's `display.monitors()` ListModel.
    // Every signal triggers an off-thread `refresh_outputs_async` so the Niri snapshot
    // postdates it; released Niri versions do not send `OutputsChanged`.
    // Coalesce synchronous property bursts (geometry + scale-factor + scale arrive together
    // in a single Wayland commit) onto one idle callback.
    let on_layout: Rc<dyn Fn()> = coalesce_on_idle({
        let sched = Rc::clone(schedule_reconcile);
        let niri = Arc::clone(niri);
        Rc::new(move || {
            log_info!("monitor", "Monitor layout changed; refreshing outputs");
            niri.refresh_outputs_async();
            sched();
        })
    });
    for monitor in display_monitors(display) {
        watch_monitor_layout(&monitor, &on_layout);
    }
    let on_layout_hotplug = Rc::clone(&on_layout);
    let sched_hotplug = Rc::clone(schedule_reconcile);
    let niri_hotplug = Arc::clone(niri);
    display
        .monitors()
        .connect_items_changed(move |list, position, removed, added| {
            log_info!(
                "monitor",
                "Received GDK monitors items_changed signal (pos={position}, removed={removed}, added={added})"
            );
            niri_hotplug.refresh_outputs_async();
            sched_hotplug();

            for idx in position..position.saturating_add(added) {
                if let Some(monitor) = list.item(idx).and_then(|obj| obj.downcast::<gdk::Monitor>().ok()) {
                    watch_monitor_layout(&monitor, &on_layout_hotplug);
                }
            }
        });
}

/// Coalesce synchronous bursts on the GTK main thread into one idle run of `cb`.
fn coalesce_on_idle(cb: Rc<dyn Fn()>) -> Rc<dyn Fn()> {
    let queued = Rc::new(Cell::new(false));
    Rc::new(move || {
        if queued.replace(true) {
            return;
        }
        let queued = Rc::clone(&queued);
        let cb = Rc::clone(&cb);
        glib::idle_add_local_once(move || {
            queued.set(false);
            cb();
        });
    })
}

/// Call `on_change` whenever `monitor` is moved, resized or rescaled.
///
/// GDK may list a monitor before the compositor has sent its geometry (width 0), and Niri sends no
/// event for a runtime scale or position change, so this is the only signal for both.
fn watch_monitor_layout(monitor: &gdk::Monitor, on_change: &Rc<dyn Fn()>) {
    for property in ["geometry", "scale-factor", "scale"] {
        let on_change = Rc::clone(on_change);
        monitor.connect_notify_local(Some(property), move |mon, _| {
            if mon.geometry().width() > 0 {
                on_change();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_coalesce_on_idle_merges_same_turn_layout_burst() {
        crate::util::run_gtk_test(|| {
            let calls = Rc::new(Cell::new(0));
            let calls_cb = Rc::clone(&calls);
            let trigger = coalesce_on_idle(Rc::new(move || calls_cb.set(calls_cb.get() + 1)));

            // Simulate geometry + scale-factor + scale firing in one Wayland commit.
            trigger();
            trigger();
            trigger();
            assert_eq!(calls.get(), 0, "callback must be deferred to idle");

            let ctx = glib::MainContext::default();
            while ctx.pending() {
                ctx.iteration(false);
            }
            assert_eq!(calls.get(), 1, "same-turn burst must coalesce into one refresh");

            // A later change must still fire.
            trigger();
            while ctx.pending() {
                ctx.iteration(false);
            }
            assert_eq!(calls.get(), 2, "subsequent layout change must fire again");
        });
    }

    #[test]
    fn test_layout_changes_of_a_known_monitor_are_reported() {
        crate::util::run_gtk_test(|| {
            let display = gdk::Display::default().unwrap();
            let Some(monitor) = display_monitors(&display)
                .into_iter()
                .find(|m| m.geometry().width() > 0)
            else {
                return;
            };
            let calls = Rc::new(Cell::new(0));
            let calls_cb = Rc::clone(&calls);
            let on_change: Rc<dyn Fn()> = Rc::new(move || calls_cb.set(calls_cb.get() + 1));
            watch_monitor_layout(&monitor, &on_change);
            monitor.notify("geometry");
            monitor.notify("scale-factor");
            monitor.notify("geometry");
            assert_eq!(
                calls.get(),
                3,
                "every layout change must be reported, not only the first"
            );
        });
    }

    #[test]
    fn test_reconcile_gate_coalesces_queued_calls_and_tracks_reentrant() {
        let gate = ReconcileGate::default();
        // Multiple triggers before the idle callback runs coalesce into 1 run.
        assert!(gate.try_schedule());
        assert!(!gate.try_schedule());
        assert!(!gate.try_schedule());

        gate.begin_run();
        assert!(
            !gate.finish_run(),
            "coalesced pre-run schedules must not trigger a second pass"
        );

        // Now triggers firing re-entrantly DURING begin_run..finish_run must queue 1 follow-up pass.
        assert!(gate.try_schedule());
        gate.begin_run();
        assert!(!gate.try_schedule());
        assert!(
            gate.finish_run(),
            "re-entrant signal during run must schedule follow-up"
        );

        // Follow-up run finishes cleanly back to IDLE.
        gate.begin_run();
        assert!(!gate.finish_run());
        assert!(gate.try_schedule());
    }

    #[test]
    fn test_sync_tray_service_toggles_lazily() {
        let slot: Rc<RefCell<Option<Arc<TrayService>>>> = Rc::new(RefCell::new(None));
        let mut cfg_disabled = AppConfig::default();
        cfg_disabled.modules.order.clear();
        cfg_disabled.modules.start = Some(Vec::new());
        cfg_disabled.modules.end = Some(vec!["clock".to_string()]);

        let mut created = 0usize;
        sync_tray_service_with(&slot, &cfg_disabled, &mut || {
            created += 1;
            Arc::new(TrayService::new_for_test())
        });
        assert!(slot.borrow().is_none(), "tray disabled -> no service");
        assert_eq!(created, 0);

        let mut cfg_enabled = cfg_disabled.clone();
        cfg_enabled.modules.end = Some(vec!["clock".to_string(), "tray".to_string()]);
        sync_tray_service_with(&slot, &cfg_enabled, &mut || {
            created += 1;
            Arc::new(TrayService::new_for_test())
        });
        let first = Arc::clone(slot.borrow().as_ref().expect("tray enabled"));
        assert_eq!(created, 1);
        assert!(!first.is_stopped());

        // Reload with tray still enabled reuses existing service instance.
        sync_tray_service_with(&slot, &cfg_enabled, &mut || {
            created += 1;
            Arc::new(TrayService::new_for_test())
        });
        let second = Arc::clone(slot.borrow().as_ref().expect("tray kept"));
        assert_eq!(created, 1);
        assert!(Arc::ptr_eq(&first, &second));

        // Removing tray shuts down and clears slot.
        sync_tray_service_with(&slot, &cfg_disabled, &mut || {
            created += 1;
            Arc::new(TrayService::new_for_test())
        });
        assert!(slot.borrow().is_none());
        assert!(first.is_stopped());
    }

    #[test]
    fn test_reconcile_monitors_does_not_leak_or_duplicate_when_bars_borrowed() {
        crate::util::run_gtk_test(|| {
            let Some(display) = gdk::Display::default() else {
                return;
            };
            let bars: Rc<RefCell<Vec<BarWindow>>> = Rc::new(RefCell::new(Vec::new()));
            let cfg = AppConfig::default();
            let niri = Arc::new(NiriService::new_mock());
            let modules = SharedModules::new(&cfg);

            reconcile_monitors(&display, &bars, &cfg, &niri, None, &modules);
            let initial_bars = bars.borrow().len();
            let before_toplevels = gtk::Window::list_toplevels().len();

            // Hold an active borrow on `bars` (e.g. re-entrant GTK callback) and reconcile.
            let guard = bars.borrow();
            let ok = reconcile_monitors(&display, &bars, &cfg, &niri, None, &modules);
            let after_toplevels = gtk::Window::list_toplevels().len();
            drop(guard);
            assert!(
                !ok,
                "Contended reconcile_monitors must return false so caller reschedules"
            );

            // Cleanup any bars we created (plus any leaked toplevels if buggy).
            for b in bars.borrow_mut().drain(..) {
                b.window.close();
            }
            modules.shutdown();

            assert_eq!(
                after_toplevels, before_toplevels,
                "Contended bars borrow must not spawn duplicate/leaked BarWindows (initial bars: {initial_bars})"
            );
        });
    }
}

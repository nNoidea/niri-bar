pub mod drag;
pub mod ipc;
pub mod model;
pub mod output_match;
pub mod state;
pub mod taskbar;
pub mod viewport;

pub use output_match::detect_monitor_output;
pub use state::AppState;

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::niri::model::{Event, WindowInfo};
use crate::niri::state::apply_state_event_with_drag;
use crate::runtime::StopSignal;

const REFRESH_IDLE: u8 = 0;
const REFRESH_RUNNING: u8 = 1;
const REFRESH_RERUN: u8 = 2;

/// Coalesces overlapping `refresh_outputs_async` requests into at most one
/// active IPC fetch plus a single follow-up pass when re-triggered mid-flight.
#[derive(Default)]
struct OutputsRefreshGate(AtomicU8);

impl OutputsRefreshGate {
    /// Returns `true` when the caller should spawn a fetch worker; returns
    /// `false` if a worker is already active (and marks it for one rerun).
    fn try_begin(&self) -> bool {
        let mut cur = self.0.load(Ordering::Acquire);
        loop {
            match cur {
                REFRESH_IDLE => {
                    match self.0.compare_exchange_weak(
                        REFRESH_IDLE,
                        REFRESH_RUNNING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return true,
                        Err(actual) => cur = actual,
                    }
                }
                REFRESH_RUNNING => {
                    match self.0.compare_exchange_weak(
                        REFRESH_RUNNING,
                        REFRESH_RERUN,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return false,
                        Err(actual) => cur = actual,
                    }
                }
                _ => return false,
            }
        }
    }

    /// Returns `true` if another trigger arrived while the fetch was in flight,
    /// keeping the gate in `RUNNING` for one follow-up pass; otherwise resets to `IDLE`.
    fn finish_or_rerun(&self) -> bool {
        let mut cur = self.0.load(Ordering::Acquire);
        loop {
            match cur {
                REFRESH_RERUN => {
                    match self.0.compare_exchange_weak(
                        REFRESH_RERUN,
                        REFRESH_RUNNING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return true,
                        Err(actual) => cur = actual,
                    }
                }
                _ => {
                    match self
                        .0
                        .compare_exchange_weak(cur, REFRESH_IDLE, Ordering::AcqRel, Ordering::Acquire)
                    {
                        Ok(_) => return false,
                        Err(actual) => cur = actual,
                    }
                }
            }
        }
    }
}

pub struct NiriService {
    pub state: Arc<Mutex<AppState>>,
    pub drag: Arc<drag::DragController>,
    pub update_tx: async_channel::Sender<()>,
    pub update_rx: async_channel::Receiver<()>,
    outputs_refresh: Arc<OutputsRefreshGate>,
    stop: StopSignal,
}

fn spawn_warm_icons_detached(windows: Vec<WindowInfo>, update_tx: async_channel::Sender<()>, stop: StopSignal) {
    if windows.is_empty() || stop.is_stopped() {
        return;
    }
    crate::runtime::spawn(async move {
        let warmed = crate::runtime::spawn_blocking(move || crate::icon::warm_window_icons_off_thread(&windows))
            .await
            .unwrap_or(false);
        if warmed && !stop.is_stopped() {
            crate::util::nudge(&update_tx);
        }
    });
}

fn spawn_initial_fetch_task(state: Arc<Mutex<AppState>>, update_tx: async_channel::Sender<()>, stop: StopSignal) {
    crate::runtime::spawn(async move {
        if stop.is_stopped() {
            return;
        }
        let outputs = ok_logged(ipc::fetch_outputs().await, "Initial outputs fetch failed");
        let windows = ok_logged(ipc::fetch_windows().await, "Initial windows fetch failed");
        let workspaces = ok_logged(ipc::fetch_workspaces().await, "Initial workspaces fetch failed");

        let mut st = crate::util::lock(&state);
        if let Some(outputs) = outputs.filter(|_| st.outputs.is_empty()) {
            st.apply_outputs_snapshot(outputs);
        }
        if let Some(ref wins) = windows {
            if st.windows.is_empty() {
                st.windows.clone_from(wins);
            }
        }
        if let Some(workspaces) = workspaces.filter(|_| st.workspaces.is_empty()) {
            st.workspaces = workspaces;
        }
        drop(st);
        crate::util::nudge(&update_tx);

        if let Some(wins) = windows {
            spawn_warm_icons_detached(wins, update_tx, stop);
        }
    });
}

async fn process_ipc_event(
    event: Event,
    state: &Arc<Mutex<AppState>>,
    drag: &drag::DragController,
    update_tx: &async_channel::Sender<()>,
    stop: &StopSignal,
) {
    log_debug!("niri", "Received IPC event: {}", event.privacy_summary());
    if let Event::OutputsChanged { outputs } = &event {
        let need_fetch_outputs = outputs.as_ref().map(|o| o.is_empty()).unwrap_or(true);
        let fetched_outputs = if need_fetch_outputs {
            ok_logged(
                ipc::fetch_outputs().await,
                "Outputs refetch failed after OutputsChanged",
            )
        } else {
            None
        };
        let fetched_workspaces = ok_logged(
            ipc::fetch_workspaces().await,
            "Workspaces refetch failed after OutputsChanged",
        );

        let mut st = crate::util::lock(state);
        let effective_outputs = outputs.clone().filter(|o| !o.is_empty()).or(fetched_outputs);
        let mut changed = st.apply_event(Event::OutputsChanged {
            outputs: effective_outputs,
        });
        if let Some(wspaces) = fetched_workspaces {
            changed |= st.apply_event(Event::WorkspacesChanged { workspaces: wspaces });
        }
        drop(st);
        if changed {
            crate::util::nudge(update_tx);
        }
        return;
    }

    if let Event::ConfigLoaded { failed: false } = &event {
        if let Some(fetched_outputs) =
            ok_logged(ipc::fetch_outputs().await, "Outputs refetch failed after ConfigLoaded")
        {
            if crate::util::lock(state).apply_outputs_snapshot(fetched_outputs) {
                crate::util::nudge(update_tx);
            }
        }
        return;
    }

    let warm_targets = match &event {
        Event::WindowsChanged { windows } => Some(windows.clone()),
        Event::WindowOpenedOrChanged { window } => Some(vec![window.clone()]),
        _ => None,
    };

    if apply_state_event_with_drag(state, drag, event) {
        crate::util::nudge(update_tx);
    }

    if let Some(wins) = warm_targets {
        spawn_warm_icons_detached(wins, update_tx.clone(), stop.clone());
    }
}

fn spawn_ipc_listener_task(
    state: Arc<Mutex<AppState>>,
    drag: Arc<drag::DragController>,
    update_tx: async_channel::Sender<()>,
    stop: StopSignal,
) {
    crate::runtime::spawn(async move {
        let mut line_buf = String::new();
        while !stop.is_stopped() {
            log_info!("niri", "Starting Niri IPC event listener loop");
            let open_res = tokio::select! {
                _ = stop.wait() => break,
                res = ipc::open_event_stream() => res,
            };
            match open_res {
                Ok(mut reader) => loop {
                    if stop.is_stopped() {
                        break;
                    }
                    let line_res = tokio::select! {
                        _ = stop.wait() => break,
                        res = ipc::read_event_line(&mut reader, &mut line_buf) => res,
                    };
                    match line_res {
                        Ok(Some(())) => {
                            let Some(event) = ipc::parse_event_line(&line_buf) else {
                                continue;
                            };
                            if stop.is_stopped() {
                                break;
                            }
                            process_ipc_event(event, &state, &drag, &update_tx, &stop).await;
                        }
                        Ok(None) => break,
                        Err(e) => {
                            log_warn!("niri", "Error reading from Niri socket: {}", e);
                            break;
                        }
                    }
                },
                Err(e) => {
                    if stop.is_stopped() {
                        break;
                    }
                    log_warn!("niri", "Niri event stream disconnected: {e}. Retrying in 1s...");
                }
            }

            if stop.is_stopped() {
                break;
            }
            tokio::select! {
                _ = stop.wait() => break,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    });
}

impl Drop for NiriService {
    fn drop(&mut self) {
        self.stop.stop();
    }
}

impl NiriService {
    /// Best-effort outputs refetch off-thread, coalescing overlapping calls so a
    /// burst of monitor signals does not open redundant Niri IPC connections.
    pub fn refresh_outputs_async(&self) {
        if self.stop.is_stopped() || !self.outputs_refresh.try_begin() {
            return;
        }
        let state = Arc::clone(&self.state);
        let tx = self.update_tx.clone();
        let stop = self.stop.clone();
        let gate = Arc::clone(&self.outputs_refresh);
        crate::runtime::spawn(async move {
            loop {
                if !stop.is_stopped() {
                    match ipc::fetch_outputs().await {
                        Ok(outputs) => {
                            if !stop.is_stopped() && crate::util::lock(&state).apply_outputs_snapshot(outputs) {
                                crate::util::nudge(&tx);
                            }
                        }
                        Err(e) => log_warn!("niri", "On-demand outputs refetch failed: {e}"),
                    }
                }
                if !gate.finish_or_rerun() || stop.is_stopped() {
                    if stop.is_stopped() {
                        gate.0.store(REFRESH_IDLE, Ordering::Release);
                    }
                    break;
                }
            }
        });
    }

    pub fn new() -> Self {
        let (update_tx, update_rx) = async_channel::unbounded::<()>();
        let state = Arc::new(Mutex::new(AppState::default()));
        let drag = Arc::new(drag::DragController::new());
        let outputs_refresh = Arc::new(OutputsRefreshGate::default());
        let stop = StopSignal::new();

        spawn_initial_fetch_task(Arc::clone(&state), update_tx.clone(), stop.clone());
        spawn_ipc_listener_task(Arc::clone(&state), Arc::clone(&drag), update_tx.clone(), stop.clone());

        Self {
            state,
            drag,
            update_tx,
            update_rx,
            outputs_refresh,
            stop,
        }
    }

    #[cfg(test)]
    pub fn new_mock() -> Self {
        let (update_tx, update_rx) = async_channel::unbounded::<()>();
        let state = Arc::new(Mutex::new(AppState::default()));
        let drag = Arc::new(drag::DragController::new());
        let outputs_refresh = Arc::new(OutputsRefreshGate::default());
        let stop = StopSignal::new();
        stop.stop();
        Self {
            state,
            drag,
            update_tx,
            update_rx,
            outputs_refresh,
            stop,
        }
    }
}

fn ok_logged<T>(res: Result<T, String>, ctx: &str) -> Option<T> {
    res.map_err(|e| log_warn!("niri", "{ctx}: {e}")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_outputs_refresh_gate_coalesces_bursts_and_reruns_once() {
        let gate = OutputsRefreshGate::default();
        assert!(gate.try_begin(), "first trigger must spawn a worker");
        assert!(!gate.try_begin(), "concurrent trigger must coalesce into rerun");
        assert!(!gate.try_begin(), "additional triggers while running stay coalesced");

        assert!(gate.finish_or_rerun(), "queued trigger must trigger one follow-up pass");
        assert!(
            !gate.finish_or_rerun(),
            "after follow-up pass with no new triggers, gate must return to idle"
        );
        assert!(gate.try_begin(), "fresh trigger after idle must spawn again");
    }

    #[test]
    fn test_niri_listener_shutdown_does_not_lose_wakeup_between_check_and_select() {
        crate::runtime::handle().block_on(async {
            let stop = StopSignal::new();

            // Simulate Drop firing right after checking `!stop.is_stopped()`,
            // before `tokio::select!` starts polling.
            assert!(!stop.is_stopped());
            stop.stop();

            let (_rd_end, _wr_end) = tokio::net::UnixStream::pair().unwrap();
            let mut reader = tokio::io::BufReader::new(_rd_end);
            let mut line = String::new();

            let res = tokio::time::timeout(Duration::from_millis(150), async {
                tokio::select! {
                    _ = stop.wait() => true,
                    _ = ipc::read_event_line_bounded(&mut reader, &mut line, 1024) => false,
                }
            })
            .await;

            assert_eq!(
                res,
                Ok(true),
                "Listener select must exit immediately when stopped before polling select!"
            );
        });
    }
}

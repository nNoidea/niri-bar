mod pulse;

use gtk::Orientation;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::config::{resolve_level, AppConfig, VolumeConfig};
use crate::modules::{poll_backoff, BarModule, ModuleCore, ModuleState, MouseButton, ScrollDirection};
pub use pulse::PulseAction;
use pulse::PulseSession;

const WRITE_ECHO_DEBOUNCE: Duration = Duration::from_millis(180);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkType {
    Speaker,
    Headphones,
    Headset,
    Bluetooth,
    Hdmi,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SinkInfo {
    pub name: String,
    pub description: String,
    pub sink_type: SinkType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeState {
    pub volume: u32,
    pub is_muted: bool,
    pub sink: SinkInfo,
}

/// Coalesce queued PulseAudio commands before sending them over the wire.
///
/// Rapid scroll/mute gestures can queue multiple redundant commands while a
/// round-trip is in flight; collapsing them prevents stale bursts without
/// losing a user's mute after scrolling (`SetVolumeAndUnmute` + `SetMute`).
pub fn coalesce_pulse_actions(first: PulseAction, rest: impl IntoIterator<Item = PulseAction>) -> Vec<PulseAction> {
    let mut out = vec![first];
    for action in rest {
        match (out.last_mut(), action) {
            (Some(last @ PulseAction::SetVolumeAndUnmute(_)), next @ PulseAction::SetVolumeAndUnmute(_)) => {
                *last = next;
            }
            (Some(last @ PulseAction::SetMute(_)), next @ PulseAction::SetMute(_)) => {
                *last = next;
            }
            (Some(last @ PulseAction::SetMute(_)), next @ PulseAction::SetVolumeAndUnmute(_)) => {
                *last = next;
            }
            (_, next) => out.push(next),
        }
    }
    out
}

pub struct VolumeModule {
    config: VolumeConfig,
    state: Arc<Mutex<Option<VolumeState>>>,
    cmd_tx: async_channel::Sender<PulseAction>,
    #[cfg(test)]
    cmd_rx: async_channel::Receiver<PulseAction>,
    core: ModuleCore,
}

impl Drop for VolumeModule {
    fn drop(&mut self) {
        self.core.shutdown();
    }
}

impl VolumeModule {
    pub fn new(config: VolumeConfig) -> Self {
        Self::new_with_worker(config, !cfg!(test))
    }

    pub fn new_with_worker(config: VolumeConfig, start_worker: bool) -> Self {
        let core = ModuleCore::new();
        let state: Arc<Mutex<Option<VolumeState>>> = Arc::new(Mutex::new(None));
        let (cmd_tx, cmd_rx) = async_channel::bounded(32);

        if start_worker {
            let st_worker = Arc::clone(&state);
            let core_worker = core.clone();
            let cfg = config.clone();
            #[cfg(test)]
            let worker_rx = cmd_rx.clone();
            #[cfg(not(test))]
            let worker_rx = cmd_rx;

            crate::runtime::spawn(async move {
                let mut fail_streak: u32 = 0;
                while !core_worker.is_stopped() {
                    let stream_res = match Self::resolve_pulse_socket() {
                        Some(path) => {
                            let connect_fut =
                                tokio::time::timeout(Duration::from_secs(2), tokio::net::UnixStream::connect(path));
                            tokio::select! {
                                biased;
                                () = core_worker.wait_stopped() => break,
                                res = connect_fut => match res {
                                    Ok(Ok(s)) => Ok(s),
                                    Ok(Err(e)) => Err(e.to_string()),
                                    Err(_) => Err("PulseAudio connect timed out".to_string()),
                                }
                            }
                        }
                        None => Err("PulseAudio socket not found".to_string()),
                    };

                    match stream_res {
                        Ok(stream) => {
                            let connected =
                                Self::run_pulse_session(stream, &worker_rx, &core_worker, &cfg, &st_worker).await;
                            if connected {
                                fail_streak = 0;
                            } else {
                                fail_streak = fail_streak.saturating_add(1);
                            }
                        }
                        Err(e) => {
                            if fail_streak == 0 {
                                log_debug!("volume", "PulseAudio unavailable ({e}); waiting for server");
                            }
                            fail_streak = fail_streak.saturating_add(1);
                        }
                    }

                    if core_worker.is_stopped() {
                        break;
                    }
                    Self::hide_after_server_loss(fail_streak, &st_worker, &core_worker);
                    let backoff = poll_backoff(Duration::from_millis(250), fail_streak, Duration::from_secs(5));
                    if core_worker.wait_timeout_async(backoff).await {
                        break;
                    }
                }
            });
        }

        Self {
            config,
            state,
            cmd_tx,
            #[cfg(test)]
            cmd_rx,
            core,
        }
    }

    /// Hide the last known level once the server has stayed away for a few attempts.
    /// A quick server restart reconnects before that, so the module does not blink.
    fn hide_after_server_loss(fail_streak: u32, state: &Mutex<Option<VolumeState>>, core: &ModuleCore) {
        const FAILED_ATTEMPTS: u32 = 3;
        if fail_streak < FAILED_ATTEMPTS {
            return;
        }
        let was_shown = crate::util::lock(state).take().is_some();
        if was_shown {
            log_debug!("volume", "PulseAudio is still unavailable; hiding the volume");
            core.broadcast(|_| ModuleState::default());
        }
    }

    /// Returns `true` if the PulseAudio handshake succeeded.
    async fn run_pulse_session(
        stream: tokio::net::UnixStream,
        cmd_rx: &async_channel::Receiver<PulseAction>,
        core: &ModuleCore,
        cfg: &VolumeConfig,
        state: &Arc<Mutex<Option<VolumeState>>>,
    ) -> bool {
        let mut session = tokio::select! {
            biased;
            () = core.wait_stopped() => return false,
            res = PulseSession::connect(stream) => match res {
                Ok(s) => s,
                Err(e) => {
                    log_debug!("volume", "PulseAudio handshake failed: {e}");
                    return false;
                }
            }
        };

        // Drop commands queued while PulseAudio was down so stale scrolls/mutes
        // are not replayed against a freshly reconnected server.
        while cmd_rx.try_recv().is_ok() {}

        let init_fetch = tokio::select! {
            biased;
            () = core.wait_stopped() => return true,
            res = session.fetch_state() => res,
        };
        if let Ok((volume, is_muted, sink)) = init_fetch {
            let st = VolumeState { volume, is_muted, sink };
            *crate::util::lock(state) = Some(st.clone());
            core.broadcast(|orient| Self::format_state_with_config(cfg, st.volume, st.is_muted, &st.sink, orient));
        }

        let mut suppress_until: Option<tokio::time::Instant> = None;
        let mut pending_refresh = false;

        'session_loop: loop {
            if core.is_stopped() {
                break;
            }

            if session.pending_event {
                session.pending_event = false;
                if suppress_until.is_some_and(|t| tokio::time::Instant::now() < t) {
                    pending_refresh = true;
                } else if !Self::refresh_and_apply(&mut session, core, cfg, state, true).await {
                    break;
                }
                continue;
            }

            let debounce_sleep = async {
                if let Some(deadline) = suppress_until {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };

            tokio::select! {
                biased;

                () = core.wait_stopped() => break,

                action_res = cmd_rx.recv() => {
                    let Ok(first_action) = action_res else { break };
                    let mut rest = Vec::new();
                    while let Ok(more) = cmd_rx.try_recv() {
                        rest.push(more);
                    }
                    let actions = coalesce_pulse_actions(first_action, rest);
                    let mut cycled_sink = false;
                    for act in actions {
                        cycled_sink |= matches!(act, PulseAction::CycleSink);
                        if let Err(e) = session.handle_action(act).await {
                            log_debug!("volume", "PulseAudio command failed: {e}");
                            break 'session_loop;
                        }
                    }
                    if cycled_sink {
                        suppress_until = None;
                        pending_refresh = false;
                        if !Self::refresh_and_apply(&mut session, core, cfg, state, false).await {
                            break;
                        }
                    } else {
                        // In pipewire-pulse, SetSinkMute/SetSinkVolume ACK before PipeWire
                        // finishes updating the node in the graph. Suppress immediate readback
                        // so stale pre-mutation state never clobbers rapid click/scroll updates.
                        suppress_until = Some(tokio::time::Instant::now() + WRITE_ECHO_DEBOUNCE);
                    }
                }

                () = debounce_sleep, if suppress_until.is_some() => {
                    suppress_until = None;
                    if pending_refresh {
                        pending_refresh = false;
                        if !Self::refresh_and_apply(&mut session, core, cfg, state, false).await {
                            break;
                        }
                    }
                }

                frame_res = session.read_next_frame() => {
                    match frame_res {
                        Ok(()) => {
                            if suppress_until.is_some_and(|t| tokio::time::Instant::now() < t) {
                                pending_refresh = true;
                            } else if !Self::refresh_and_apply(&mut session, core, cfg, state, true).await {
                                break;
                            }
                        }
                        Err(e) => {
                            if !core.is_stopped() {
                                log_debug!("volume", "PulseAudio stream closed ({e})");
                            }
                            break;
                        }
                    }
                }
            }
        }
        true
    }

    async fn refresh_and_apply(
        session: &mut PulseSession,
        core: &ModuleCore,
        cfg: &VolumeConfig,
        state: &Arc<Mutex<Option<VolumeState>>>,
        auto_unmute_on_vol_change: bool,
    ) -> bool {
        let (volume, mut is_muted, sink) = match session.fetch_state().await {
            Ok(st) => st,
            Err(e) => {
                log_debug!("volume", "Failed to read PulseAudio state: {e}");
                return false;
            }
        };

        let old = crate::util::lock(state).clone();
        if let Some(ref prev) = old {
            if auto_unmute_on_vol_change && prev.is_muted && is_muted && volume != prev.volume && sink == prev.sink {
                let _ = session.set_default_mute(false).await;
                is_muted = false;
            }
        }

        let next = VolumeState { volume, is_muted, sink };
        if old.as_ref() != Some(&next) {
            *crate::util::lock(state) = Some(next.clone());
            core.broadcast(|orient| {
                Self::format_state_with_config(cfg, next.volume, next.is_muted, &next.sink, orient)
            });
        }
        true
    }

    pub fn compute_scroll_volume(current_vol: u32, step: u32, max_volume: u32, direction: ScrollDirection) -> u32 {
        let step = if step == 0 { 10 } else { step };
        let max_vol = if max_volume == 0 { 100 } else { max_volume };
        match direction {
            ScrollDirection::Up => current_vol.saturating_add(step).min(max_vol),
            ScrollDirection::Down => current_vol.saturating_sub(step),
        }
    }

    pub fn classify_sink(
        name: &str,
        desc: &str,
        form_factor: Option<&str>,
        icon_name: Option<&str>,
        bus: Option<&str>,
        active_port: Option<&str>,
    ) -> SinkType {
        let name_lower = name.to_lowercase();
        let desc_lower = desc.to_lowercase();
        let ff_lower = form_factor.unwrap_or("").to_lowercase();
        let icon_lower = icon_name.unwrap_or("").to_lowercase();
        let bus_lower = bus.unwrap_or("").to_lowercase();
        let port_lower = active_port.unwrap_or("").to_lowercase();

        let is_bluetooth =
            bus_lower == "bluetooth" || name_lower.starts_with("bluez_") || icon_lower.contains("bluetooth");

        let is_headset = ff_lower == "headset"
            || icon_lower.contains("headset")
            || port_lower.contains("headset")
            || desc_lower.contains("headset");

        let is_headphones = ff_lower == "headphone"
            || icon_lower.contains("headphone")
            || port_lower.contains("headphone")
            || desc_lower.contains("headphone")
            || desc_lower.contains("earphone")
            || desc_lower.contains("buds")
            || desc_lower.contains("airpod");

        let is_hdmi = name_lower.contains("hdmi")
            || desc_lower.contains("hdmi")
            || desc_lower.contains("displayport")
            || port_lower.contains("hdmi");

        if is_bluetooth {
            SinkType::Bluetooth
        } else if is_headphones {
            SinkType::Headphones
        } else if is_headset {
            SinkType::Headset
        } else if is_hdmi {
            SinkType::Hdmi
        } else {
            SinkType::Speaker
        }
    }

    pub fn adapt_icon_for_sink(formatted: &str, sink_type: SinkType) -> String {
        let speaker_icons = ["", "", ""];
        let target_icon = match sink_type {
            SinkType::Bluetooth | SinkType::Headphones | SinkType::Headset => "󰋋",
            SinkType::Hdmi => "󰍹",
            SinkType::Speaker => return formatted.to_string(),
        };

        for ic in speaker_icons {
            if formatted.starts_with(ic) {
                return formatted.replacen(ic, target_icon, 1);
            }
        }

        formatted.to_string()
    }

    pub fn format_state_with_config(
        config: &VolumeConfig,
        volume: u32,
        is_muted: bool,
        sink: &SinkInfo,
        _orientation: Orientation,
    ) -> ModuleState {
        let mut css_classes = Vec::new();
        let special = if is_muted { Some("muted") } else { None };

        let is_bt = sink.sink_type == SinkType::Bluetooth;
        let is_hp = matches!(sink.sink_type, SinkType::Headphones | SinkType::Headset);
        let is_hdmi = sink.sink_type == SinkType::Hdmi;

        let custom_levels = config.get_levels_for_sink(is_bt, is_hp, is_hdmi);
        let levels_map = custom_levels.unwrap_or(&config.levels);

        let (mut formatted, threshold_opt) = resolve_level(levels_map, volume, special);

        if custom_levels.is_none() {
            formatted = Self::adapt_icon_for_sink(&formatted, sink.sink_type);
        }

        if is_muted || volume == 0 {
            css_classes.push("muted".to_string());
        }
        if let Some(t) = threshold_opt {
            css_classes.push(format!("level-{t}"));
        }

        match sink.sink_type {
            SinkType::Speaker => css_classes.push("sink-speaker".to_string()),
            SinkType::Headphones => {
                css_classes.push("sink-headphones".to_string());
            }
            SinkType::Headset => {
                css_classes.push("sink-headset".to_string());
                css_classes.push("sink-headphones".to_string());
            }
            SinkType::Bluetooth => {
                css_classes.push("sink-bluetooth".to_string());
                css_classes.push("sink-headphones".to_string());
            }
            SinkType::Hdmi => css_classes.push("sink-hdmi".to_string()),
        }

        let type_label = match sink.sink_type {
            SinkType::Speaker => "Speaker",
            SinkType::Headphones => "Headphones",
            SinkType::Headset => "Headset",
            SinkType::Bluetooth => "Bluetooth",
            SinkType::Hdmi => "HDMI",
        };

        let tooltip = format!("[{type_label}] {desc}", desc = sink.description);

        ModuleState {
            text: Some(formatted),
            tooltip: Some(tooltip),
            css_classes,
        }
    }

    fn dispatch_immediate_update(&self, st: &VolumeState) {
        self.core
            .broadcast(|orient| Self::format_state_with_config(&self.config, st.volume, st.is_muted, &st.sink, orient));
    }
}

impl BarModule for VolumeModule {
    fn name(&self) -> &'static str {
        "volume"
    }

    fn config_matches(&self, cfg: &AppConfig) -> bool {
        self.config == cfg.volume
    }

    fn supports_scroll(&self) -> bool {
        true
    }

    fn current_state(&self, orientation: Orientation) -> ModuleState {
        let guard = crate::util::lock(&self.state);
        match guard.as_ref() {
            Some(st) => Self::format_state_with_config(&self.config, st.volume, st.is_muted, &st.sink, orientation),
            None => ModuleState::default(),
        }
    }

    fn core(&self) -> &ModuleCore {
        &self.core
    }

    fn click_commands(&self) -> (Option<&str>, Option<&str>, Option<&str>) {
        self.config.click.commands()
    }

    fn handle_click(&self, button: MouseButton) {
        if self.config.click.try_run(button) {
            return;
        }
        match button {
            MouseButton::Left => {
                let (updated, action) = {
                    let mut guard = crate::util::lock(&self.state);
                    let Some(ref mut st) = *guard else { return };
                    if st.volume == 0 {
                        let step = if self.config.step == 0 { 10 } else { self.config.step };
                        let max_vol = if self.config.max_volume == 0 {
                            100
                        } else {
                            self.config.max_volume
                        };
                        let target_vol = step.min(max_vol);
                        st.volume = target_vol;
                        st.is_muted = false;
                        (st.clone(), PulseAction::SetVolumeAndUnmute(target_vol))
                    } else {
                        st.is_muted = !st.is_muted;
                        (st.clone(), PulseAction::SetMute(st.is_muted))
                    }
                };
                self.dispatch_immediate_update(&updated);
                let _ = self.cmd_tx.try_send(action);
            }
            MouseButton::Right => {
                let _ = self.cmd_tx.try_send(PulseAction::CycleSink);
            }
            MouseButton::Middle => {}
        }
    }

    fn handle_scroll(&self, direction: ScrollDirection) {
        let updated = {
            let mut guard = crate::util::lock(&self.state);
            let Some(ref mut st) = *guard else { return };
            let target_vol =
                Self::compute_scroll_volume(st.volume, self.config.step, self.config.max_volume, direction);
            st.volume = target_vol;
            st.is_muted = false;
            st.clone()
        };
        self.dispatch_immediate_update(&updated);
        let _ = self.cmd_tx.try_send(PulseAction::SetVolumeAndUnmute(updated.volume));
    }

    fn is_clickable(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pulseaudio::protocol;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    impl SinkInfo {
        pub fn speaker() -> Self {
            Self {
                name: "default_speaker".to_string(),
                description: "Speaker".to_string(),
                sink_type: SinkType::Speaker,
            }
        }

        pub fn bluetooth_headset(name: &str, desc: &str) -> Self {
            Self {
                name: name.to_string(),
                description: desc.to_string(),
                sink_type: SinkType::Bluetooth,
            }
        }

        pub fn headphones(name: &str, desc: &str) -> Self {
            Self {
                name: name.to_string(),
                description: desc.to_string(),
                sink_type: SinkType::Headphones,
            }
        }

        pub fn hdmi(name: &str, desc: &str) -> Self {
            Self {
                name: name.to_string(),
                description: desc.to_string(),
                sink_type: SinkType::Hdmi,
            }
        }
    }

    #[test]
    fn test_volume_is_hidden_once_the_server_stays_away() {
        let module = VolumeModule::new_with_worker(VolumeConfig::default(), false);
        *crate::util::lock(&module.state) = Some(VolumeState {
            volume: 40,
            is_muted: false,
            sink: SinkInfo::speaker(),
        });
        let rx = module.core.subscribe(Orientation::Vertical);

        VolumeModule::hide_after_server_loss(2, &module.state, &module.core);
        assert!(rx.try_recv().is_err(), "a quick restart must not blink");
        assert!(crate::util::lock(&module.state).is_some());

        VolumeModule::hide_after_server_loss(3, &module.state, &module.core);
        let shown = rx.try_recv().expect("the stale level must be taken down");
        assert!(shown.text.is_none());
        assert!(module.current_state(Orientation::Vertical).text.is_none());

        VolumeModule::hide_after_server_loss(4, &module.state, &module.core);
        assert!(rx.try_recv().is_err(), "nothing left to hide");
    }

    #[test]
    fn test_volume_format_and_levels() {
        let config = VolumeConfig::default();
        let speaker = SinkInfo::speaker();

        // 0%
        let s0 = VolumeModule::format_state_with_config(&config, 0, false, &speaker, Orientation::Vertical);
        assert_eq!(s0.text.as_deref(), Some("\n0%"));
        assert!(s0.css_classes.contains(&"level-0".to_string()));
        assert!(s0.css_classes.contains(&"muted".to_string()));
        assert!(s0.css_classes.contains(&"sink-speaker".to_string()));

        // 20% -> level-1 (1 wave), NOT muted
        let s20 = VolumeModule::format_state_with_config(&config, 20, false, &speaker, Orientation::Vertical);
        assert_eq!(s20.text.as_deref(), Some("\n20%"));
        assert!(s20.css_classes.contains(&"level-1".to_string()));
        assert!(!s20.css_classes.contains(&"muted".to_string()));

        // 50% -> level-1 (1 wave)
        let s50 = VolumeModule::format_state_with_config(&config, 50, false, &speaker, Orientation::Vertical);
        assert_eq!(s50.text.as_deref(), Some("\n50%"));
        assert!(s50.css_classes.contains(&"level-1".to_string()));

        // 80% -> level-1 (1 wave)
        let s80 = VolumeModule::format_state_with_config(&config, 80, false, &speaker, Orientation::Vertical);
        assert_eq!(s80.text.as_deref(), Some("\n80%"));
        assert!(s80.css_classes.contains(&"level-1".to_string()));

        // 100% -> level-100 (max volume icon only at exactly 100%)
        let s100 = VolumeModule::format_state_with_config(&config, 100, false, &speaker, Orientation::Vertical);
        assert_eq!(s100.text.as_deref(), Some("\n100%"));
        assert!(s100.css_classes.contains(&"level-100".to_string()));

        // Muted
        let s_mut = VolumeModule::format_state_with_config(&config, 80, true, &speaker, Orientation::Vertical);
        assert_eq!(s_mut.text.as_deref(), Some("\nM"));
        assert!(s_mut.css_classes.contains(&"muted".to_string()));
        assert_eq!(s_mut.tooltip.as_deref(), Some("[Speaker] Speaker"));
    }

    #[test]
    fn test_volume_output_icons_and_classes() {
        let config = VolumeConfig::default();

        // Bluetooth headset
        let bt = SinkInfo::bluetooth_headset("bluez_sink", "Example BT Buds");
        let s_bt = VolumeModule::format_state_with_config(&config, 80, false, &bt, Orientation::Vertical);
        assert_eq!(s_bt.text.as_deref(), Some("󰋋\n80%"));
        assert!(s_bt.css_classes.contains(&"sink-bluetooth".to_string()));
        assert!(s_bt.css_classes.contains(&"sink-headphones".to_string()));
        assert_eq!(s_bt.tooltip.as_deref(), Some("[Bluetooth] Example BT Buds"));

        // Bluetooth muted
        let s_bt_mut = VolumeModule::format_state_with_config(&config, 80, true, &bt, Orientation::Vertical);
        assert_eq!(s_bt_mut.text.as_deref(), Some("󰋋\nM"));

        // Wired Headphones
        let hp = SinkInfo::headphones("alsa_hp", "Studio Headphones");
        let s_hp = VolumeModule::format_state_with_config(&config, 65, false, &hp, Orientation::Vertical);
        assert_eq!(s_hp.text.as_deref(), Some("󰋋\n65%"));
        assert!(s_hp.css_classes.contains(&"sink-headphones".to_string()));

        // HDMI
        let hdmi = SinkInfo::hdmi("alsa_hdmi", "External Display HDMI");
        let s_hdmi = VolumeModule::format_state_with_config(&config, 50, false, &hdmi, Orientation::Vertical);
        assert_eq!(s_hdmi.text.as_deref(), Some("󰍹\n50%"));
        assert!(s_hdmi.css_classes.contains(&"sink-hdmi".to_string()));
    }

    #[test]
    fn test_volume_custom_output_levels() {
        let mut custom_bt = std::collections::HashMap::new();
        custom_bt.insert("0".to_string(), "󰂰\n%v%".to_string());
        custom_bt.insert("1".to_string(), "󰂯\n%v%".to_string());
        custom_bt.insert("muted".to_string(), "󰂲\nM".to_string());

        let config = VolumeConfig {
            levels_bluetooth: Some(custom_bt),
            ..Default::default()
        };

        let bt = SinkInfo::bluetooth_headset("bluez_sink", "Example BT Buds");
        let s_bt = VolumeModule::format_state_with_config(&config, 75, false, &bt, Orientation::Vertical);
        assert_eq!(s_bt.text.as_deref(), Some("󰂯\n75%"));

        let s_bt_mut = VolumeModule::format_state_with_config(&config, 75, true, &bt, Orientation::Vertical);
        assert_eq!(s_bt_mut.text.as_deref(), Some("󰂲\nM"));
    }

    #[test]
    fn test_volume_initial_state_before_fetch_is_hidden() {
        let module = VolumeModule::new_with_worker(VolumeConfig::default(), false);
        assert!(
            module.current_state(Orientation::Vertical).text.is_none(),
            "Volume module must stay hidden until first real PulseAudio reading arrives"
        );
    }

    #[test]
    fn test_coalesce_pulse_actions() {
        assert_eq!(
            coalesce_pulse_actions(
                PulseAction::SetVolumeAndUnmute(20),
                [PulseAction::SetVolumeAndUnmute(30), PulseAction::SetVolumeAndUnmute(45)]
            ),
            vec![PulseAction::SetVolumeAndUnmute(45)]
        );
        assert_eq!(
            coalesce_pulse_actions(
                PulseAction::SetMute(true),
                [PulseAction::SetMute(false), PulseAction::SetMute(true)]
            ),
            vec![PulseAction::SetMute(true)]
        );
        assert_eq!(
            coalesce_pulse_actions(PulseAction::SetMute(true), [PulseAction::SetVolumeAndUnmute(55)]),
            vec![PulseAction::SetVolumeAndUnmute(55)]
        );
        assert_eq!(
            coalesce_pulse_actions(PulseAction::SetVolumeAndUnmute(55), [PulseAction::SetMute(true)]),
            vec![PulseAction::SetVolumeAndUnmute(55), PulseAction::SetMute(true)]
        );
    }

    #[test]
    fn test_volume_click_and_scroll_behavior() {
        let config = VolumeConfig::default();
        let module = VolumeModule::new(config);

        // When volume is 0, clicking left should set volume to step (10) and un-mute
        *crate::util::lock(&module.state) = Some(VolumeState {
            volume: 0,
            is_muted: true,
            sink: SinkInfo::speaker(),
        });
        module.handle_click(MouseButton::Left);
        {
            let guard = crate::util::lock(&module.state);
            let st = guard.as_ref().unwrap();
            assert_eq!(st.volume, 10);
            assert!(!st.is_muted);
        }
        assert_eq!(module.cmd_rx.try_recv().ok(), Some(PulseAction::SetVolumeAndUnmute(10)));

        // When volume is 50, clicking left should toggle mute while preserving volume 50
        *crate::util::lock(&module.state) = Some(VolumeState {
            volume: 50,
            is_muted: false,
            sink: SinkInfo::speaker(),
        });
        module.handle_click(MouseButton::Left);
        {
            let guard = crate::util::lock(&module.state);
            let st = guard.as_ref().unwrap();
            assert_eq!(st.volume, 50);
            assert!(st.is_muted);
        }
        assert_eq!(module.cmd_rx.try_recv().ok(), Some(PulseAction::SetMute(true)));

        // Clicking left again un-mutes and retains volume 50
        module.handle_click(MouseButton::Left);
        {
            let guard = crate::util::lock(&module.state);
            let st = guard.as_ref().unwrap();
            assert_eq!(st.volume, 50);
            assert!(!st.is_muted);
        }
        assert_eq!(module.cmd_rx.try_recv().ok(), Some(PulseAction::SetMute(false)));

        // Right click cycles sink
        module.handle_click(MouseButton::Right);
        assert_eq!(module.cmd_rx.try_recv().ok(), Some(PulseAction::CycleSink));

        // Scroll up increases volume and unmutes
        crate::util::lock(&module.state).as_mut().unwrap().is_muted = true;
        module.handle_scroll(ScrollDirection::Up);
        {
            let guard = crate::util::lock(&module.state);
            let st = guard.as_ref().unwrap();
            assert_eq!(st.volume, 60);
            assert!(!st.is_muted);
        }
        assert_eq!(module.cmd_rx.try_recv().ok(), Some(PulseAction::SetVolumeAndUnmute(60)));

        // Middle click with default config (None) is a no-op
        module.handle_click(MouseButton::Middle);
        assert!(module.cmd_rx.try_recv().is_err());
    }

    #[test]
    fn test_compute_scroll_volume() {
        // Default step (10) and default max (100)
        assert_eq!(VolumeModule::compute_scroll_volume(50, 0, 0, ScrollDirection::Up), 60);
        assert_eq!(VolumeModule::compute_scroll_volume(50, 0, 0, ScrollDirection::Down), 40);
        assert_eq!(VolumeModule::compute_scroll_volume(95, 0, 0, ScrollDirection::Up), 100);
        assert_eq!(VolumeModule::compute_scroll_volume(5, 0, 0, ScrollDirection::Down), 0);

        // Custom step (5) and custom max (150)
        assert_eq!(
            VolumeModule::compute_scroll_volume(100, 5, 150, ScrollDirection::Up),
            105
        );
        assert_eq!(
            VolumeModule::compute_scroll_volume(148, 5, 150, ScrollDirection::Up),
            150
        );
        assert_eq!(
            VolumeModule::compute_scroll_volume(100, 5, 150, ScrollDirection::Down),
            95
        );
    }

    /// `sink_vol_pct` that makes the mock server hang up on `SetSinkVolume`.
    const REJECT_SET_VOLUME: u32 = u32::MAX;

    async fn run_mock_pulse_server(
        mut server_sock: tokio::net::UnixStream,
        sink_vol_pct: u32,
        sink_muted: bool,
        on_unmute: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) {
        use std::sync::atomic::Ordering;

        let ver = protocol::MAX_VERSION;
        let mut hdr = [0u8; protocol::DESCRIPTOR_SIZE];
        let mut buf = Vec::new();
        let mut out = Vec::new();

        while server_sock.read_exact(&mut hdr).await.is_ok() {
            let desc = protocol::read_descriptor(&mut &hdr[..]).expect("parse desc");
            buf.resize(protocol::DESCRIPTOR_SIZE + desc.length as usize, 0);
            buf[..protocol::DESCRIPTOR_SIZE].copy_from_slice(&hdr);
            if server_sock
                .read_exact(&mut buf[protocol::DESCRIPTOR_SIZE..])
                .await
                .is_err()
            {
                break;
            }
            let (seq, cmd) = protocol::read_command_message(&mut &buf[..], ver).expect("parse cmd");
            out.clear();
            match cmd {
                protocol::Command::Auth(_) => {
                    protocol::write_reply_message(
                        &mut out,
                        seq,
                        &protocol::AuthReply {
                            version: ver,
                            use_shm: false,
                            use_memfd: false,
                        },
                        ver,
                    )
                    .expect("auth reply");
                }
                protocol::Command::SetClientName(_) => {
                    protocol::write_reply_message(&mut out, seq, &protocol::SetClientNameReply { client_id: 1 }, ver)
                        .expect("name reply");
                }
                protocol::Command::SetSinkMute(req) => {
                    if !req.mute {
                        if let Some(flag) = on_unmute.as_ref() {
                            flag.store(true, Ordering::SeqCst);
                        }
                    }
                    protocol::write_ack_message(&mut out, seq).expect("ack");
                }
                protocol::Command::SetSinkVolume(_) if sink_vol_pct == REJECT_SET_VOLUME => break,
                protocol::Command::Subscribe(_)
                | protocol::Command::SetSinkVolume(_)
                | protocol::Command::SetDefaultSink(_) => {
                    protocol::write_ack_message(&mut out, seq).expect("ack");
                }
                protocol::Command::GetServerInfo => {
                    let srv = protocol::ServerInfo {
                        default_sink_name: Some(c"alsa_output.speaker".to_owned()),
                        ..Default::default()
                    };
                    protocol::write_reply_message(&mut out, seq, &srv, ver).expect("srv reply");
                }
                protocol::Command::GetSinkInfoList => {
                    let mut sink = protocol::SinkInfo::new_dummy(1);
                    sink.name = c"alsa_output.speaker".to_owned();
                    sink.description = Some(c"Speaker".to_owned());
                    sink.cvolume = VolumeModule::pct_to_channel_volume(sink_vol_pct, 2);
                    sink.muted = sink_muted;
                    let sinks: protocol::SinkInfoList = vec![sink];
                    protocol::write_reply_message(&mut out, seq, &sinks, ver).expect("sinks reply");
                }
                _ => break,
            }
            if server_sock.write_all(&out).await.is_err() {
                break;
            }
        }
    }

    #[test]
    fn test_volume_is_set_before_unmuting() {
        crate::runtime::handle().block_on(async move {
            let (client_sock, server_sock) = tokio::net::UnixStream::pair().unwrap();
            // The server hangs up on SetSinkVolume, so an earlier unmute is the only one it can see.
            let unmuted = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let server = crate::runtime::spawn(run_mock_pulse_server(
                server_sock,
                REJECT_SET_VOLUME,
                true,
                Some(Arc::clone(&unmuted)),
            ));
            let mut session = PulseSession::connect(client_sock).await.unwrap();
            let result = session.handle_action(PulseAction::SetVolumeAndUnmute(20)).await;
            assert!(result.is_err());
            assert!(
                !unmuted.load(std::sync::atomic::Ordering::SeqCst),
                "unmuting before the new level is set plays the old level"
            );
            drop(session);
            server.await.unwrap();
        });
    }

    #[test]
    fn test_run_pulse_session_spam_mute_does_not_clobber_optimistic_state() {
        crate::runtime::handle().block_on(async move {
            let (client_sock, server_sock) =
                tokio::net::UnixStream::pair().expect("UnixStream::pair must succeed in tests");

            // Mock a pipewire-pulse server where GetSinkInfoList lags behind SetSinkMute ACKs.
            let server_task = crate::runtime::spawn(run_mock_pulse_server(server_sock, 50, false, None));

            let module = VolumeModule::new_with_worker(VolumeConfig::default(), false);
            let cmd_rx = module.cmd_rx.clone();
            let core = module.core.clone();
            let cfg = module.config.clone();
            let st_worker = Arc::clone(&module.state);

            let session_task = crate::runtime::spawn(async move {
                VolumeModule::run_pulse_session(client_sock, &cmd_rx, &core, &cfg, &st_worker).await;
            });

            // Wait briefly for initial handshake + state fetch
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(
                !crate::util::lock(&module.state).as_ref().unwrap().is_muted,
                "Initial fetch must populate unmuted state"
            );

            // Click 1: should mute -> true, and NOT be reverted to false by a premature post-ACK GetSinkInfoList!
            module.handle_click(MouseButton::Left);
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(
                crate::util::lock(&module.state).as_ref().unwrap().is_muted,
                "Optimistic mute state was clobbered by stale post-ACK GetSinkInfoList!"
            );

            // Click 2: should unmute -> false
            module.handle_click(MouseButton::Left);
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(!crate::util::lock(&module.state).as_ref().unwrap().is_muted);

            // Click 3: should mute -> true
            module.handle_click(MouseButton::Left);
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(crate::util::lock(&module.state).as_ref().unwrap().is_muted);

            module.shutdown();
            let _ = session_task.await;
            let _ = server_task.await;
        });
    }

    #[test]
    fn test_refresh_and_apply_auto_unmutes_on_external_volume_change() {
        use std::sync::atomic::{AtomicBool, Ordering};

        crate::runtime::handle().block_on(async move {
            let (client_sock, server_sock) =
                tokio::net::UnixStream::pair().expect("UnixStream::pair must succeed in tests");
            let saw_unmute = Arc::new(AtomicBool::new(false));
            let server_task = crate::runtime::spawn(run_mock_pulse_server(
                server_sock,
                65,
                true,
                Some(Arc::clone(&saw_unmute)),
            ));

            let mut session = PulseSession::connect(client_sock).await.expect("connect");
            let module = VolumeModule::new_with_worker(VolumeConfig::default(), false);
            *crate::util::lock(&module.state) = Some(VolumeState {
                volume: 50,
                is_muted: true,
                sink: SinkInfo {
                    name: "alsa_output.speaker".to_string(),
                    description: "Speaker".to_string(),
                    sink_type: SinkType::Speaker,
                },
            });

            assert!(
                VolumeModule::refresh_and_apply(&mut session, &module.core, &module.config, &module.state, true).await
            );
            assert!(
                saw_unmute.load(Ordering::SeqCst),
                "External volume change while muted must trigger auto-unmute"
            );
            assert!(!crate::util::lock(&module.state).as_ref().unwrap().is_muted);

            drop(session);
            let _ = server_task.await;
        });
    }

    #[test]
    fn test_volume_overamplification_format() {
        let config = VolumeConfig {
            max_volume: 150,
            ..Default::default()
        };
        let speaker = SinkInfo::speaker();
        let s = VolumeModule::format_state_with_config(&config, 150, false, &speaker, Orientation::Vertical);
        assert_eq!(s.text.as_deref(), Some("\n150%"));
        assert!(s.css_classes.contains(&"level-100".to_string()));
        assert_eq!(s.tooltip.as_deref(), Some("[Speaker] Speaker"));
    }

    #[test]
    fn test_adapt_icon_for_all_sink_types() {
        // Speaker keeps original icons
        assert_eq!(VolumeModule::adapt_icon_for_sink("\n50%", SinkType::Speaker), "\n50%");
        assert_eq!(VolumeModule::adapt_icon_for_sink("\nM", SinkType::Speaker), "\nM");

        // Headset / Bluetooth / Headphones adapt to 󰋋
        assert_eq!(VolumeModule::adapt_icon_for_sink("\n50%", SinkType::Headset), "󰋋\n50%");
        assert_eq!(
            VolumeModule::adapt_icon_for_sink("\n100%", SinkType::Bluetooth),
            "󰋋\n100%"
        );
        assert_eq!(VolumeModule::adapt_icon_for_sink("\nM", SinkType::Headphones), "󰋋\nM");

        // HDMI adapts to 󰍹
        assert_eq!(VolumeModule::adapt_icon_for_sink("\n50%", SinkType::Hdmi), "󰍹\n50%");
    }

    #[test]
    fn test_classify_sink() {
        let n = VolumeModule::classify_sink;
        // Plain speaker is the default.
        assert_eq!(
            n("alsa_output", "Example HD Audio Speaker", None, None, None, None),
            SinkType::Speaker
        );
        // Bluetooth via bus, bluez_ prefix, or icon.
        assert_eq!(
            n("bluez_sink.01", "Speaker", None, None, None, None),
            SinkType::Bluetooth
        );
        assert_eq!(
            n(
                "alsa_bt",
                "Speaker",
                None,
                Some("audio-bluetooth"),
                Some("bluetooth"),
                None
            ),
            SinkType::Bluetooth
        );
        // Bluetooth headphones keep the Bluetooth type (not plain Headphones).
        assert_eq!(
            n("bluez_sink.01", "BT Headphone", None, None, Some("bluetooth"), None),
            SinkType::Bluetooth
        );
        // Wired headphones via form factor, desc keywords, or port.
        assert_eq!(
            n("alsa_hp", "Headphones", Some("headphone"), None, None, None),
            SinkType::Headphones
        );
        assert_eq!(
            n("alsa_hp", "Studio Earphones", None, None, None, None),
            SinkType::Headphones
        );
        assert_eq!(
            n("alsa_hp", "Wireless Buds", None, None, None, None),
            SinkType::Headphones
        );
        assert_eq!(
            n("alsa_hp", "Output", None, None, None, Some("headphone")),
            SinkType::Headphones
        );
        // Headset without headphone markers.
        assert_eq!(
            n("usb_dongle", "USB Headset", None, None, None, None),
            SinkType::Headset
        );
        // HDMI via name, desc, or DisplayPort alias.
        assert_eq!(n("alsa_hdmi", "Output", None, None, None, None), SinkType::Hdmi);
        assert_eq!(
            n("alsa_dp", "DisplayPort Monitor", None, None, None, None),
            SinkType::Hdmi
        );
    }

    #[test]
    fn test_run_pulse_session_discards_stale_commands_and_reports_handshake() {
        crate::runtime::handle().block_on(async move {
            // 1. Handshake failure (peer closes immediately) returns false so caller backs off.
            let (client_bad, server_bad) = tokio::net::UnixStream::pair().unwrap();
            drop(server_bad);
            let mod_bad = VolumeModule::new_with_worker(VolumeConfig::default(), false);
            let ok_bad = VolumeModule::run_pulse_session(
                client_bad,
                &mod_bad.cmd_rx,
                &mod_bad.core,
                &mod_bad.config,
                &mod_bad.state,
            )
            .await;
            assert!(!ok_bad, "Failed handshake must return false");

            // 2. Commands queued before reconnect are drained on connect and not replayed.
            let (client_sock, server_sock) = tokio::net::UnixStream::pair().unwrap();
            let saw_unmute = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let server_task = crate::runtime::spawn(run_mock_pulse_server(
                server_sock,
                50,
                true,
                Some(Arc::clone(&saw_unmute)),
            ));

            let module = VolumeModule::new_with_worker(VolumeConfig::default(), false);
            module.cmd_tx.try_send(PulseAction::SetMute(false)).unwrap();

            let cmd_rx = module.cmd_rx.clone();
            let core = module.core.clone();
            let cfg = module.config.clone();
            let st_worker = Arc::clone(&module.state);
            let session_task = crate::runtime::spawn(async move {
                VolumeModule::run_pulse_session(client_sock, &cmd_rx, &core, &cfg, &st_worker).await
            });

            tokio::time::sleep(Duration::from_millis(30)).await;
            assert!(
                !saw_unmute.load(std::sync::atomic::Ordering::SeqCst),
                "Stale command queued before reconnect must be discarded"
            );
            module.shutdown();
            assert!(session_task.await.unwrap());
            let _ = server_task.await;
        });
    }

    #[test]
    fn test_volume_shutdown_signals_stop() {
        let module = VolumeModule::new_with_worker(VolumeConfig::default(), false);
        assert!(!module.is_stopped());
        module.shutdown();
        assert!(module.is_stopped());
    }
}

use gtk::Orientation;
use std::collections::HashMap;
use std::fs;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::config::{resolve_mode, AppConfig, BluetoothConfig};
use crate::dbus::{dbus_variant_bool, dbus_variant_str, spawn_dbus_trigger, system_bus};
use crate::modules::{
    run_program_async, spawn_dbus_poller, BarModule, DbusPollSpec, ModuleCore, ModuleState, MouseButton,
};

pub(crate) type BluezManagedObjects =
    HashMap<zbus::OwnedObjectPath, HashMap<String, HashMap<String, zbus::OwnedVariant>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BluetoothState {
    Absent,
    Off,
    Loading,
    On,
    Connected { count: usize, device_name: Option<String> },
}

pub struct BluetoothModule {
    config: BluetoothConfig,
    /// Last known state. Updated by the background worker; `current_state`
    /// formats this cache so the GTK thread never does blocking BlueZ D-Bus I/O.
    last: Arc<Mutex<BluetoothState>>,
    fast_poll: Arc<AtomicBool>,
    core: ModuleCore,
}

impl Drop for BluetoothModule {
    fn drop(&mut self) {
        self.core.shutdown();
    }
}

impl BluetoothModule {
    pub fn new(config: BluetoothConfig) -> Self {
        Self::new_with_worker(config, true)
    }

    fn new_with_worker(config: BluetoothConfig, spawn_worker: bool) -> Self {
        let core = ModuleCore::new();
        let cfg = config.clone();
        // Hidden until the worker's first reading: no sysfs I/O on the GTK thread
        // and no guessed "Off" while the adapter may be on.
        let last: Arc<Mutex<BluetoothState>> = Arc::new(Mutex::new(BluetoothState::Absent));
        let fast_poll = Arc::new(AtomicBool::new(false));

        if spawn_worker {
            spawn_dbus_poller(
                core.clone(),
                Arc::clone(&last),
                DbusPollSpec {
                    tag: "bluetooth",
                    base_interval: Duration::from_secs(10),
                    max_interval: Duration::from_secs(30),
                    fast_poll: Some(Arc::clone(&fast_poll)),
                    degraded_msg: "No Bluetooth adapter found; hiding module",
                    degraded_is_warn: false,
                    is_transitional: |s| *s == BluetoothState::Loading,
                },
                Self::subscribe_triggers,
                Self::read_bluetooth_state_full,
                move |state, orient| Self::format_state_with_config(&cfg, state, orient),
            );
        }

        Self {
            config,
            last,
            fast_poll,
            core,
        }
    }

    /// Subscribe to BlueZ signals. Worker-owned: renewed periodically and
    /// unsubscribed automatically when `DbusSubscriptions` is dropped.
    fn subscribe_triggers(core: &ModuleCore) -> Vec<tokio::task::JoinHandle<()>> {
        vec![
            spawn_dbus_trigger(
                core,
                "org.bluez",
                "org.freedesktop.DBus.Properties",
                Some("PropertiesChanged"),
            ),
            spawn_dbus_trigger(core, "org.bluez", "org.freedesktop.DBus.ObjectManager", None),
        ]
    }

    /// `(readable, unblocked)`: whether rfkill state could be determined.
    /// Unreadable (no rfkill subsystem) counts as unblocked — absence of a
    /// kill switch must not fake a blocked adapter — but is reported as
    /// unreadable so the worker can tell "no data" from "unblocked".
    fn read_rfkill() -> (bool, bool) {
        if let Ok(entries) = fs::read_dir("/sys/class/rfkill") {
            let mut found_bt = false;
            for entry in entries.flatten() {
                let type_path = entry.path().join("type");
                let state_path = entry.path().join("state");

                let t = fs::read_to_string(type_path).unwrap_or_default();
                if t.trim() == "bluetooth" {
                    found_bt = true;
                    let s = fs::read_to_string(state_path).unwrap_or_default();
                    if s.trim() != "1" {
                        return (true, false);
                    }
                }
            }
            if found_bt {
                return (true, true);
            }
        }
        (false, true)
    }

    pub fn parse_bluez_properties(
        powered: bool,
        power_state: Option<&str>,
        devices: &[(&str, bool)],
    ) -> BluetoothState {
        if let Some(state_str) = power_state {
            if state_str.contains("enabling") || state_str.contains("disabling") {
                return BluetoothState::Loading;
            }
        }

        if !powered {
            return BluetoothState::Off;
        }

        let mut connected_count = 0;
        let mut first_name = None;

        for &(name, connected) in devices {
            if connected {
                connected_count += 1;
                if first_name.is_none() && !name.is_empty() {
                    first_name = Some(name.to_string());
                }
            }
        }

        if connected_count > 0 {
            BluetoothState::Connected {
                count: connected_count,
                device_name: first_name,
            }
        } else {
            BluetoothState::On
        }
    }

    pub(crate) fn parse_managed_objects(objects: &BluezManagedObjects) -> Option<BluetoothState> {
        let mut sorted: Vec<_> = objects.iter().collect();
        sorted.sort_by_key(|(path, _)| path.as_str());

        let mut adapter_found = false;
        let mut any_powered = false;
        let mut any_loading = false;
        let mut devices = Vec::new();

        for (_, ifaces) in sorted {
            if let Some(props) = ifaces.get("org.bluez.Adapter1") {
                adapter_found = true;
                if let Some(b) = props.get("Powered").and_then(|v| dbus_variant_bool(v.deref())) {
                    any_powered |= b;
                }
                if let Some(st) = props.get("PowerState").and_then(|v| dbus_variant_str(v.deref())) {
                    if st.contains("enabling") || st.contains("disabling") {
                        any_loading = true;
                    }
                }
            }
            if let Some(props) = ifaces.get("org.bluez.Device1") {
                let is_connected = props
                    .get("Connected")
                    .and_then(|v| dbus_variant_bool(v.deref()))
                    .unwrap_or(false);
                let dev_name = props
                    .get("Alias")
                    .or_else(|| props.get("Name"))
                    .and_then(|v| dbus_variant_str(v.deref()))
                    .map(str::to_string)
                    .unwrap_or_default();
                devices.push((dev_name, is_connected));
            }
        }

        if !adapter_found {
            return None;
        }

        let dev_refs: Vec<(&str, bool)> = devices.iter().map(|(n, c)| (n.as_str(), *c)).collect();
        Some(Self::parse_bluez_properties(
            any_powered,
            any_loading.then_some("enabling"),
            &dev_refs,
        ))
    }

    async fn read_bluetooth_state_dbus() -> Option<BluetoothState> {
        let conn = system_bus().await?;
        let res = tokio::time::timeout(
            Duration::from_millis(500),
            conn.call_method(
                Some("org.bluez"),
                "/",
                Some("org.freedesktop.DBus.ObjectManager"),
                "GetManagedObjects",
                &(),
            ),
        )
        .await;
        let msg = match res {
            Ok(Ok(m)) => m,
            Ok(Err(e)) => {
                log_debug!("bluetooth", "BlueZ GetManagedObjects failed: {e}");
                return None;
            }
            Err(_) => {
                log_debug!("bluetooth", "BlueZ GetManagedObjects timed out");
                return None;
            }
        };
        let objects: BluezManagedObjects = msg.body().deserialize().ok()?;
        Self::parse_managed_objects(&objects)
    }

    /// State plus backend health. `healthy` is false when no usable adapter
    /// could be determined (BlueZ down/absent with inconclusive rfkill) —
    /// the worker backs off and the toggle refuses to fire blind commands.
    /// An explicitly rfkill-blocked adapter is `Off` but healthy.
    pub async fn read_bluetooth_state_full() -> (BluetoothState, bool) {
        let (rfkill_ok, unblocked) = crate::runtime::spawn_blocking(Self::read_rfkill)
            .await
            .unwrap_or((false, true));
        if !unblocked {
            return (BluetoothState::Off, true);
        }

        match Self::read_bluetooth_state_dbus().await {
            Some(state) => (state, true),
            None => {
                if rfkill_ok {
                    (BluetoothState::Off, true)
                } else {
                    (BluetoothState::Absent, false)
                }
            }
        }
    }

    pub fn toggle_commands_for_state(state: &BluetoothState) -> Vec<(String, &'static [&'static str])> {
        let btctl = crate::modules::resolve_helper("bluetoothctl");
        let rfkill = crate::modules::resolve_helper("rfkill");
        match state {
            BluetoothState::On | BluetoothState::Connected { .. } => {
                vec![(btctl, &["power", "off"]), (rfkill, &["block", "bluetooth"])]
            }
            BluetoothState::Off | BluetoothState::Loading => {
                vec![(rfkill, &["unblock", "bluetooth"]), (btctl, &["power", "on"])]
            }
            BluetoothState::Absent => Vec::new(),
        }
    }

    fn toggle_bluetooth(core: ModuleCore, fast_poll: Arc<AtomicBool>) {
        // Decide off-thread on the shared Tokio runtime.
        crate::runtime::spawn(async move {
            let (state, healthy) = Self::read_bluetooth_state_full().await;
            if !healthy || state == BluetoothState::Absent {
                log_warn!("bluetooth", "Toggle ignored: no bluetooth adapter found");
                core.notify();
                return;
            }
            let cmds = crate::runtime::spawn_blocking(move || Self::toggle_commands_for_state(&state))
                .await
                .unwrap_or_default();
            if !cmds.is_empty() {
                let run_all = async {
                    for (program, args) in &cmds {
                        run_program_async(program, args).await;
                    }
                };
                if tokio::time::timeout(Duration::from_secs(10), run_all).await.is_err() {
                    log_warn!("bluetooth", "Bluetooth toggle command timed out");
                }
                fast_poll.store(true, Ordering::SeqCst);
                core.notify();
            }
        });
    }

    pub fn format_state_with_config(
        config: &BluetoothConfig,
        state: &BluetoothState,
        _orientation: Orientation,
    ) -> ModuleState {
        let mut css_classes = Vec::new();

        let (mode_key, tooltip, placeholders) = match state {
            BluetoothState::Absent => {
                return ModuleState {
                    text: None,
                    tooltip: Some("No Bluetooth adapter".to_string()),
                    css_classes: vec!["disabled".to_string(), "no-adapter".to_string()],
                };
            }
            BluetoothState::Off => {
                css_classes.push("disabled".to_string());
                css_classes.push("off".to_string());
                (
                    "off",
                    "(0 Connected)".to_string(),
                    vec![("%d", "Off".into()), ("%c", "0".into())],
                )
            }
            BluetoothState::Loading => {
                css_classes.push("loading".to_string());
                (
                    "loading",
                    "(0 Connected)".to_string(),
                    vec![("%d", "...".into()), ("%c", "0".into())],
                )
            }
            BluetoothState::On => (
                "on",
                "(0 Connected)".to_string(),
                vec![("%d", "On".into()), ("%c", "0".into())],
            ),
            BluetoothState::Connected { count, device_name } => {
                css_classes.push("connected".to_string());
                let dev_str = device_name.as_deref().unwrap_or("Connected");
                (
                    "connected",
                    format!("({count} Connected)"),
                    vec![("%d", dev_str.to_string()), ("%c", count.to_string())],
                )
            }
        };

        let placeholder_refs: Vec<(&str, &str)> = placeholders.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let formatted = if mode_key == "loading" && !config.modes.contains_key("loading") {
            "󰂯\n...".to_string()
        } else {
            resolve_mode(&config.modes, mode_key, &placeholder_refs)
        };

        ModuleState {
            text: Some(formatted),
            tooltip: Some(tooltip),
            css_classes,
        }
    }
}

impl BarModule for BluetoothModule {
    fn name(&self) -> &'static str {
        "bluetooth"
    }

    fn config_matches(&self, cfg: &AppConfig) -> bool {
        self.config == cfg.bluetooth
    }

    fn current_state(&self, orientation: Orientation) -> ModuleState {
        // Lock-only: background worker owns BlueZ freshness (see `new`).
        let state = crate::util::lock(&self.last).clone();
        Self::format_state_with_config(&self.config, &state, orientation)
    }

    fn core(&self) -> &ModuleCore {
        &self.core
    }

    fn click_commands(&self) -> (Option<&str>, Option<&str>, Option<&str>) {
        self.config.click.commands()
    }

    fn handle_click(&self, button: MouseButton) {
        if self.config.click.try_run(button) {
            self.core.notify();
        } else if button == MouseButton::Left {
            {
                let mut guard = crate::util::lock(&self.last);
                if *guard == BluetoothState::Absent {
                    log_debug!("bluetooth", "Toggle ignored: no adapter present");
                    return;
                }
                *guard = BluetoothState::Loading;
            }
            self.core
                .broadcast(|orient| Self::format_state_with_config(&self.config, &BluetoothState::Loading, orient));
            Self::toggle_bluetooth(self.core.clone(), Arc::clone(&self.fast_poll));
        }
    }

    fn is_clickable(&self) -> bool {
        // Left always toggles; right/middle optional.
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bluetooth_modes() {
        let config = BluetoothConfig::default();

        // Off
        let state_off = BluetoothModule::format_state_with_config(&config, &BluetoothState::Off, Orientation::Vertical);
        assert_eq!(state_off.text.as_deref(), Some("󰂲\nOff"));
        assert_eq!(state_off.tooltip.as_deref(), Some("(0 Connected)"));
        assert!(state_off.css_classes.contains(&"disabled".to_string()));
        assert!(state_off.css_classes.contains(&"off".to_string()));

        // Loading
        let state_loading =
            BluetoothModule::format_state_with_config(&config, &BluetoothState::Loading, Orientation::Vertical);
        assert_eq!(state_loading.text.as_deref(), Some("󰂯\n..."));
        assert_eq!(state_loading.tooltip.as_deref(), Some("(0 Connected)"));
        assert!(state_loading.css_classes.contains(&"loading".to_string()));

        // On, disconnected
        let state_on = BluetoothModule::format_state_with_config(&config, &BluetoothState::On, Orientation::Vertical);
        assert_eq!(state_on.text.as_deref(), Some("\nOn"));
        assert_eq!(state_on.tooltip.as_deref(), Some("(0 Connected)"));

        // Connected (default mode indicator)
        let state_conn = BluetoothModule::format_state_with_config(
            &config,
            &BluetoothState::Connected {
                count: 1,
                device_name: Some("WH-1000XM4".to_string()),
            },
            Orientation::Vertical,
        );
        assert_eq!(state_conn.text.as_deref(), Some("󰂱\nOn"));
        assert_eq!(state_conn.tooltip.as_deref(), Some("(1 Connected)"));
        assert!(state_conn.css_classes.contains(&"connected".to_string()));

        // Connected with custom placeholder mode
        let mut custom_modes = std::collections::HashMap::new();
        custom_modes.insert("connected".to_string(), "󰂱\n%d".to_string());
        let custom_cfg = BluetoothConfig {
            modes: custom_modes,
            ..Default::default()
        };
        let custom_state_conn = BluetoothModule::format_state_with_config(
            &custom_cfg,
            &BluetoothState::Connected {
                count: 1,
                device_name: Some("WH-1000XM4".to_string()),
            },
            Orientation::Vertical,
        );
        assert_eq!(custom_state_conn.text.as_deref(), Some("󰂱\nWH-1000XM4"));
    }

    #[test]
    fn test_bluetooth_custom_loading_mode() {
        let mut modes = std::collections::HashMap::new();
        modes.insert("loading".to_string(), "󰑮\nWait".to_string());
        let config = BluetoothConfig {
            modes,
            ..Default::default()
        };

        let state_loading =
            BluetoothModule::format_state_with_config(&config, &BluetoothState::Loading, Orientation::Vertical);
        assert_eq!(state_loading.text.as_deref(), Some("󰑮\nWait"));
        assert!(state_loading.css_classes.contains(&"loading".to_string()));
    }

    #[test]
    fn test_parse_bluez_properties() {
        // Powered off
        let state = BluetoothModule::parse_bluez_properties(false, Some("off"), &[]);
        assert_eq!(state, BluetoothState::Off);

        // Enabling / Disabling
        let state = BluetoothModule::parse_bluez_properties(false, Some("off-enabling"), &[]);
        assert_eq!(state, BluetoothState::Loading);

        // Powered on with no connected devices
        let state = BluetoothModule::parse_bluez_properties(true, Some("on"), &[("WH-1000XM4", false)]);
        assert_eq!(state, BluetoothState::On);

        // Powered on with 2 connected devices
        let state =
            BluetoothModule::parse_bluez_properties(true, Some("on"), &[("WH-1000XM4", true), ("MX Master 3S", true)]);
        assert_eq!(
            state,
            BluetoothState::Connected {
                count: 2,
                device_name: Some("WH-1000XM4".to_string()),
            }
        );
    }

    #[test]
    fn test_bluetooth_initial_state_before_fetch_is_hidden() {
        let m = BluetoothModule::new_with_worker(BluetoothConfig::default(), false);
        assert!(
            m.current_state(Orientation::Vertical).text.is_none(),
            "Bluetooth module must stay hidden until first reading arrives"
        );
    }

    #[test]
    fn test_current_state_uses_cached_last() {
        // `current_state` must be lock-only (no BlueZ D-Bus on GTK thread).
        let m = BluetoothModule::new_with_worker(BluetoothConfig::default(), false);
        let cached = BluetoothState::On;
        *crate::util::lock(&m.last) = cached.clone();
        let expected = BluetoothModule::format_state_with_config(&m.config, &cached, Orientation::Vertical);
        let got = m.current_state(Orientation::Vertical);
        assert_eq!(got.text, expected.text);
        assert_eq!(got.tooltip, expected.tooltip);
    }

    #[test]
    fn test_bluetooth_absent_state_formatting_hides() {
        let config = BluetoothConfig::default();

        // Absent state always formats with None text, hiding the widget completely
        let state_hidden =
            BluetoothModule::format_state_with_config(&config, &BluetoothState::Absent, Orientation::Vertical);
        assert_eq!(state_hidden.text, None);
        assert!(state_hidden.css_classes.contains(&"no-adapter".to_string()));
    }

    #[test]
    fn test_parse_bluez_managed_objects_map() {
        use std::collections::HashMap;
        let mut objects: BluezManagedObjects = HashMap::new();

        let mut adapter_props = HashMap::new();
        adapter_props.insert(
            "Powered".to_string(),
            zbus::OwnedVariant::try_from(zbus::Variant::from(true)).unwrap(),
        );
        adapter_props.insert(
            "PowerState".to_string(),
            zbus::OwnedVariant::try_from(zbus::Variant::from("on")).unwrap(),
        );
        let mut adapter_ifaces = HashMap::new();
        adapter_ifaces.insert("org.bluez.Adapter1".to_string(), adapter_props);
        objects.insert(
            zbus::OwnedObjectPath::try_from("/org/bluez/hci0").unwrap(),
            adapter_ifaces,
        );

        let mut dev_props = HashMap::new();
        dev_props.insert(
            "Connected".to_string(),
            zbus::OwnedVariant::try_from(zbus::Variant::from(true)).unwrap(),
        );
        dev_props.insert(
            "Alias".to_string(),
            zbus::OwnedVariant::try_from(zbus::Variant::from("Example Buds")).unwrap(),
        );
        let mut dev_ifaces = HashMap::new();
        dev_ifaces.insert("org.bluez.Device1".to_string(), dev_props);
        objects.insert(
            zbus::OwnedObjectPath::try_from("/org/bluez/hci0/dev_AA_BB").unwrap(),
            dev_ifaces,
        );

        let state = BluetoothModule::parse_managed_objects(&objects).expect("Should parse BlueZ managed objects");
        assert_eq!(
            state,
            BluetoothState::Connected {
                count: 1,
                device_name: Some("Example Buds".to_string()),
            }
        );
    }

    #[test]
    fn test_bluetooth_toggle_commands_for_state() {
        let on_cmds = BluetoothModule::toggle_commands_for_state(&BluetoothState::On);
        assert_eq!(on_cmds.len(), 2);
        assert!(on_cmds[0].0.ends_with("bluetoothctl"));
        assert_eq!(on_cmds[0].1, &["power", "off"]);
        assert!(on_cmds[1].0.ends_with("rfkill"));
        assert_eq!(on_cmds[1].1, &["block", "bluetooth"]);

        let conn_cmds = BluetoothModule::toggle_commands_for_state(&BluetoothState::Connected {
            count: 1,
            device_name: Some("Headset".into()),
        });
        assert_eq!(conn_cmds.len(), 2);
        assert!(conn_cmds[0].0.ends_with("bluetoothctl"));
        assert_eq!(conn_cmds[0].1, &["power", "off"]);
        assert!(conn_cmds[1].0.ends_with("rfkill"));
        assert_eq!(conn_cmds[1].1, &["block", "bluetooth"]);

        let off_cmds = BluetoothModule::toggle_commands_for_state(&BluetoothState::Off);
        assert_eq!(off_cmds.len(), 2);
        assert!(off_cmds[0].0.ends_with("rfkill"));
        assert_eq!(off_cmds[0].1, &["unblock", "bluetooth"]);
        assert!(off_cmds[1].0.ends_with("bluetoothctl"));
        assert_eq!(off_cmds[1].1, &["power", "on"]);

        let load_cmds = BluetoothModule::toggle_commands_for_state(&BluetoothState::Loading);
        assert_eq!(load_cmds.len(), 2);
        assert!(load_cmds[0].0.ends_with("rfkill"));
        assert_eq!(load_cmds[0].1, &["unblock", "bluetooth"]);
        assert!(load_cmds[1].0.ends_with("bluetoothctl"));
        assert_eq!(load_cmds[1].1, &["power", "on"]);

        assert!(BluetoothModule::toggle_commands_for_state(&BluetoothState::Absent).is_empty());
    }

    #[test]
    fn test_parse_managed_objects_multi_adapter_and_multi_device_deterministic() {
        use std::collections::HashMap;
        let make_adapter = |powered: bool, pstate: &str| {
            let mut props = HashMap::new();
            props.insert(
                "Powered".to_string(),
                zbus::OwnedVariant::try_from(zbus::Variant::from(powered)).unwrap(),
            );
            props.insert(
                "PowerState".to_string(),
                zbus::OwnedVariant::try_from(zbus::Variant::from(pstate)).unwrap(),
            );
            let mut ifaces = HashMap::new();
            ifaces.insert("org.bluez.Adapter1".to_string(), props);
            ifaces
        };
        let make_device = |alias: &str, connected: bool| {
            let mut props = HashMap::new();
            props.insert(
                "Connected".to_string(),
                zbus::OwnedVariant::try_from(zbus::Variant::from(connected)).unwrap(),
            );
            props.insert(
                "Alias".to_string(),
                zbus::OwnedVariant::try_from(zbus::Variant::from(alias)).unwrap(),
            );
            let mut ifaces = HashMap::new();
            ifaces.insert("org.bluez.Device1".to_string(), props);
            ifaces
        };

        // Run repeatedly across random HashMap seeds to confirm deterministic outcome
        for _ in 0..20 {
            let mut objects: BluezManagedObjects = HashMap::new();
            // hci0 is powered on, hci1 is powered off
            objects.insert(
                zbus::OwnedObjectPath::try_from("/org/bluez/hci0").unwrap(),
                make_adapter(true, "on"),
            );
            objects.insert(
                zbus::OwnedObjectPath::try_from("/org/bluez/hci1").unwrap(),
                make_adapter(false, "off"),
            );
            objects.insert(
                zbus::OwnedObjectPath::try_from("/org/bluez/hci0/dev_ZZ_YY").unwrap(),
                make_device("Zebra Device", true),
            );
            objects.insert(
                zbus::OwnedObjectPath::try_from("/org/bluez/hci0/dev_AA_BB").unwrap(),
                make_device("Alpha Device", true),
            );

            let state = BluetoothModule::parse_managed_objects(&objects).unwrap();
            assert_eq!(
                state,
                BluetoothState::Connected {
                    count: 2,
                    device_name: Some("Alpha Device".to_string()),
                }
            );
        }

        // If any adapter is enabling/disabling, report Loading
        let mut loading_objs: BluezManagedObjects = HashMap::new();
        loading_objs.insert(
            zbus::OwnedObjectPath::try_from("/org/bluez/hci0").unwrap(),
            make_adapter(false, "off-enabling"),
        );
        loading_objs.insert(
            zbus::OwnedObjectPath::try_from("/org/bluez/hci1").unwrap(),
            make_adapter(true, "on"),
        );
        assert_eq!(
            BluetoothModule::parse_managed_objects(&loading_objs),
            Some(BluetoothState::Loading)
        );
    }

    #[test]
    fn test_handle_click_while_absent_does_not_get_stuck_in_loading() {
        let core = ModuleCore::new();
        core.shutdown();
        let m = BluetoothModule {
            config: BluetoothConfig::default(),
            last: Arc::new(Mutex::new(BluetoothState::Absent)),
            fast_poll: Arc::new(AtomicBool::new(false)),
            core,
        };
        m.handle_click(MouseButton::Left);
        assert_eq!(
            *crate::util::lock(&m.last),
            BluetoothState::Absent,
            "Clicking absent bluetooth module must not enter stuck Loading state"
        );
    }
}

use gtk::Orientation;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::config::{resolve_level, AppConfig, BatteryConfig};
use crate::dbus::{dbus_get_property, spawn_dbus_trigger, system_bus};
use crate::modules::{spawn_dbus_poller, BarModule, DbusPollSpec, ModuleCore, ModuleState};

const UPOWER_DEST: &str = "org.freedesktop.UPower";
const UPOWER_DISPLAY_DEV: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const UPOWER_DEV_IFACE: &str = "org.freedesktop.UPower.Device";

pub struct BatteryModule {
    config: BatteryConfig,
    /// Last known raw reading `(capacity, status, plugged)`. Updated by the
    /// background worker; `current_state` formats this cache purely in memory
    /// so the GTK thread never does blocking UPower or sysfs I/O.
    last: Arc<Mutex<Option<(u8, String, bool)>>>,
    core: ModuleCore,
}

impl BatteryModule {
    pub fn new(config: BatteryConfig) -> Self {
        let core = ModuleCore::new();
        let cfg = config.clone();
        // Start empty without blocking GTK main thread; `spawn_dbus_poller`
        // immediately runs `first_pass` off-thread on the Tokio runtime.
        let last: Arc<Mutex<Option<(u8, String, bool)>>> = Arc::new(Mutex::new(None));

        spawn_dbus_poller(
            core.clone(),
            Arc::clone(&last),
            DbusPollSpec {
                tag: "battery",
                base_interval: Duration::from_secs(10),
                max_interval: Duration::from_secs(60),
                fast_poll: None,
                degraded_msg: "Power sources unreadable; backing off",
                degraded_is_warn: true,
                is_transitional: |_| false,
            },
            Self::subscribe_triggers,
            Self::read_battery_full,
            move |bat_opt, orient| match bat_opt {
                Some((cap, status, plugged)) => Self::format_state_with_plugged(&cfg, *cap, status, *plugged, orient),
                None => Self::no_battery_state(),
            },
        );

        Self { config, last, core }
    }

    /// Subscribe to UPower signals. Worker-owned: renewed periodically and
    /// unsubscribed automatically when `DbusSubscriptions` is dropped.
    fn subscribe_triggers(core: &ModuleCore) -> Vec<tokio::task::JoinHandle<()>> {
        vec![spawn_dbus_trigger(
            core,
            UPOWER_DEST,
            "org.freedesktop.DBus.Properties",
            Some("PropertiesChanged"),
        )]
    }

    pub fn parse_upower_state(state: u32) -> &'static str {
        match state {
            // UPower: 0 Unknown, 1 Charging, 2 Discharging, 3 Empty,
            // 4 Fully charged, 5 Pending charge, 6 Pending discharge.
            0 => "Unknown",
            1 | 5 => "Charging",
            2 | 6 => "Discharging",
            3 => "Empty",
            4 => "Full",
            _ => "Unknown",
        }
    }

    pub fn is_valid_upower_battery(is_present: bool, device_type: u32) -> bool {
        // UPower device types: 2 = Battery, 3 = UPS
        is_present && (device_type == 2 || device_type == 3)
    }

    pub fn round_upower_percentage(pct: f64) -> u8 {
        if pct.is_nan() {
            return 0;
        }
        pct.round().clamp(0.0, 100.0) as u8
    }

    async fn read_battery_upower() -> Option<(u8, String, bool)> {
        let conn = system_bus().await?;

        let (present_v, type_v, pct_v, state_v) = tokio::join!(
            dbus_get_property(&conn, UPOWER_DEST, UPOWER_DISPLAY_DEV, UPOWER_DEV_IFACE, "IsPresent"),
            dbus_get_property(&conn, UPOWER_DEST, UPOWER_DISPLAY_DEV, UPOWER_DEV_IFACE, "Type"),
            dbus_get_property(&conn, UPOWER_DEST, UPOWER_DISPLAY_DEV, UPOWER_DEV_IFACE, "Percentage"),
            dbus_get_property(&conn, UPOWER_DEST, UPOWER_DISPLAY_DEV, UPOWER_DEV_IFACE, "State"),
        );

        let is_present = bool::try_from(present_v?).ok()?;
        let dev_type = u32::try_from(type_v?).ok()?;

        if !Self::is_valid_upower_battery(is_present, dev_type) {
            return None;
        }

        let percentage = Self::round_upower_percentage(f64::try_from(pct_v?).ok()?);
        let state_u32 = u32::try_from(state_v?).ok()?;
        let status = Self::parse_upower_state(state_u32).to_string();
        let plugged = if let Some(p) = Self::status_implies_plugged(&status) {
            p
        } else {
            let st_clone = status.clone();
            crate::runtime::spawn_blocking(move || Self::determine_plugged_in(&st_clone))
                .await
                .unwrap_or(false)
        };

        Some((percentage, status, plugged))
    }

    /// Reading plus source health. Healthy when UPower answers, when a
    /// present battery is readable via sysfs, or when no battery exists at
    /// all (desktops idle cheaply). Unhealthy only when a present battery is
    /// unreadable from every source.
    async fn read_battery_full() -> (Option<(u8, String, bool)>, bool) {
        if let Some(upower_bat) = Self::read_battery_upower().await {
            return (Some(upower_bat), true);
        }

        let (sys_opt, present) = crate::runtime::spawn_blocking(Self::read_battery_sysfs)
            .await
            .unwrap_or((None, false));
        if !present {
            return (None, true);
        }
        let healthy = sys_opt.is_some();
        (sys_opt, healthy)
    }

    /// Sysfs scan plus whether any `BAT*` device exists at all.
    fn read_battery_sysfs() -> (Option<(u8, String, bool)>, bool) {
        let mut present = false;
        if let Ok(entries) = fs::read_dir("/sys/class/power_supply") {
            let mut sorted: Vec<_> = entries.flatten().collect();
            sorted.sort_by_key(|e| e.file_name());
            for entry in sorted {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with("BAT") {
                    present = true;
                    let cap_path = entry.path().join("capacity");
                    let status_path = entry.path().join("status");

                    let cap = fs::read_to_string(cap_path)
                        .ok()
                        .and_then(|s| s.trim().parse::<u8>().ok());
                    let status = fs::read_to_string(status_path)
                        .unwrap_or_else(|_| "Discharging".into())
                        .trim()
                        .to_string();

                    if let Some(c) = cap {
                        let plugged = Self::determine_plugged_in(&status);
                        return (Some((c.min(100), status, plugged)), true);
                    }
                }
            }
        }
        (None, present)
    }

    fn status_implies_plugged(status: &str) -> Option<bool> {
        if status.eq_ignore_ascii_case("Charging")
            || status.eq_ignore_ascii_case("Full")
            || status.eq_ignore_ascii_case("Not charging")
        {
            Some(true)
        } else if status.eq_ignore_ascii_case("Discharging") {
            Some(false)
        } else {
            None
        }
    }

    fn determine_plugged_in(status: &str) -> bool {
        if let Some(plugged) = Self::status_implies_plugged(status) {
            return plugged;
        }
        if let Ok(entries) = fs::read_dir("/sys/class/power_supply") {
            let mut sorted: Vec<_> = entries.flatten().collect();
            sorted.sort_by_key(|e| e.file_name());
            for entry in sorted {
                if let Ok(online) = fs::read_to_string(entry.path().join("online")) {
                    if online.trim() == "1" {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn format_state_with_plugged(
        config: &BatteryConfig,
        cap: u8,
        status: &str,
        plugged: bool,
        _orientation: Orientation,
    ) -> ModuleState {
        let is_full = status.eq_ignore_ascii_case("Full") || (plugged && cap >= 100);
        let mut css_classes = Vec::new();

        let special = if is_full && config.levels.contains_key("full") {
            css_classes.push("full".to_string());
            if plugged {
                css_classes.push("charging".to_string());
            }
            Some("full")
        } else if plugged {
            css_classes.push("charging".to_string());
            Some("charging")
        } else {
            if cap <= config.critical_threshold {
                css_classes.push("critical".to_string());
            } else if cap <= config.warning_threshold {
                css_classes.push("warning".to_string());
            }
            None
        };

        let (formatted, threshold_opt) = resolve_level(&config.levels, cap as u32, special);

        if let Some(t) = threshold_opt {
            css_classes.push(format!("level-{t}"));
        }

        let tooltip = if plugged {
            "Plugged".to_string()
        } else {
            "Unplugged".to_string()
        };

        ModuleState {
            text: Some(formatted),
            tooltip: Some(tooltip),
            css_classes,
        }
    }

    #[cfg(test)]
    fn format_state_static(config: &BatteryConfig, cap: u8, status: &str, orientation: Orientation) -> ModuleState {
        let plugged = Self::status_implies_plugged(status).unwrap_or(false);
        Self::format_state_with_plugged(config, cap, status, plugged, orientation)
    }
    fn no_battery_state() -> ModuleState {
        ModuleState {
            text: None,
            tooltip: Some("No battery".into()),
            css_classes: vec!["no-battery".to_string()],
        }
    }
}

impl Drop for BatteryModule {
    fn drop(&mut self) {
        self.core.shutdown();
    }
}

impl BarModule for BatteryModule {
    fn name(&self) -> &'static str {
        "battery"
    }

    fn config_matches(&self, cfg: &AppConfig) -> bool {
        self.config == cfg.battery
    }

    fn current_state(&self, orientation: Orientation) -> ModuleState {
        // Lock-only: background worker owns UPower/sysfs freshness (see `new`).
        if let Some((cap, status, plugged)) = crate::util::lock(&self.last).clone() {
            Self::format_state_with_plugged(&self.config, cap, &status, plugged, orientation)
        } else {
            Self::no_battery_state()
        }
    }

    fn core(&self) -> &ModuleCore {
        &self.core
    }

    fn click_commands(&self) -> (Option<&str>, Option<&str>, Option<&str>) {
        self.config.click.commands()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_battery_tooltip_plugged_unplugged() {
        let config = BatteryConfig::default();

        let state_charging = BatteryModule::format_state_static(&config, 80, "Charging", Orientation::Vertical);
        assert_eq!(state_charging.tooltip.as_deref(), Some("Plugged"));
        assert_eq!(state_charging.text.as_deref(), Some("\n80%"));
        assert!(state_charging.css_classes.contains(&"charging".to_string()));

        let state_discharging = BatteryModule::format_state_static(&config, 80, "Discharging", Orientation::Vertical);
        assert_eq!(state_discharging.tooltip.as_deref(), Some("Unplugged"));
        assert_eq!(state_discharging.text.as_deref(), Some("\n80%"));
        assert!(!state_discharging.css_classes.contains(&"charging".to_string()));
    }

    #[test]
    fn test_battery_full_state() {
        let config = BatteryConfig::default();

        let state_full = BatteryModule::format_state_static(&config, 100, "Full", Orientation::Vertical);
        assert_eq!(state_full.tooltip.as_deref(), Some("Plugged"));
        assert_eq!(state_full.text.as_deref(), Some("\nFull"));
        assert!(state_full.css_classes.contains(&"full".to_string()));

        let state_plugged_100 = BatteryModule::format_state_static(&config, 100, "Not charging", Orientation::Vertical);
        assert_eq!(state_plugged_100.text.as_deref(), Some("\nFull"));
    }

    #[test]
    fn test_battery_thresholds() {
        let config = BatteryConfig {
            warning_threshold: 30,
            critical_threshold: 15,
            ..Default::default()
        };

        // Critical <= 15
        let state_crit = BatteryModule::format_state_static(&config, 10, "Discharging", Orientation::Vertical);
        assert!(state_crit.css_classes.contains(&"critical".to_string()));
        assert!(!state_crit.css_classes.contains(&"warning".to_string()));

        // Warning <= 30
        let state_warn = BatteryModule::format_state_static(&config, 25, "Discharging", Orientation::Vertical);
        assert!(state_warn.css_classes.contains(&"warning".to_string()));
        assert!(!state_warn.css_classes.contains(&"critical".to_string()));

        // Normal > 30
        let state_norm = BatteryModule::format_state_static(&config, 50, "Discharging", Orientation::Vertical);
        assert!(!state_norm.css_classes.contains(&"warning".to_string()));
        assert!(!state_norm.css_classes.contains(&"critical".to_string()));
    }

    #[test]
    fn test_parse_upower_state() {
        assert_eq!(BatteryModule::parse_upower_state(1), "Charging");
        assert_eq!(BatteryModule::parse_upower_state(2), "Discharging");
        assert_eq!(BatteryModule::parse_upower_state(3), "Empty");
        assert_eq!(BatteryModule::parse_upower_state(4), "Full");
        assert_eq!(BatteryModule::parse_upower_state(5), "Charging");
        assert_eq!(BatteryModule::parse_upower_state(6), "Discharging");
        assert_eq!(BatteryModule::parse_upower_state(999), "Unknown");
    }

    #[test]
    fn test_current_state_uses_cached_last() {
        // `current_state` must be lock-only (no UPower D-Bus or sysfs on GTK thread).
        let m = BatteryModule::new(BatteryConfig::default());
        let cached = crate::util::lock(&m.last).clone();
        let expected = match cached {
            Some((cap, status, plugged)) => {
                BatteryModule::format_state_with_plugged(&m.config, cap, &status, plugged, Orientation::Vertical)
            }
            None => BatteryModule::no_battery_state(),
        };
        let got = m.current_state(Orientation::Vertical);
        assert_eq!(got.text, expected.text);
        assert_eq!(got.tooltip, expected.tooltip);
    }

    #[test]
    fn test_round_upower_percentage() {
        assert_eq!(BatteryModule::round_upower_percentage(99.6), 100);
        assert_eq!(BatteryModule::round_upower_percentage(49.4), 49);
        assert_eq!(BatteryModule::round_upower_percentage(-5.0), 0);
        assert_eq!(BatteryModule::round_upower_percentage(105.0), 100);
        assert_eq!(BatteryModule::round_upower_percentage(f64::NAN), 0);
    }

    #[test]
    fn test_format_state_with_plugged_unknown_status() {
        let config = BatteryConfig::default();
        let plugged_unknown =
            BatteryModule::format_state_with_plugged(&config, 80, "Unknown", true, Orientation::Vertical);
        assert_eq!(plugged_unknown.tooltip.as_deref(), Some("Plugged"));
        assert!(plugged_unknown.css_classes.contains(&"charging".to_string()));

        let unplugged_unknown =
            BatteryModule::format_state_with_plugged(&config, 20, "Unknown", false, Orientation::Vertical);
        assert_eq!(unplugged_unknown.tooltip.as_deref(), Some("Unplugged"));
        assert!(unplugged_unknown.css_classes.contains(&"warning".to_string()));
        assert!(!unplugged_unknown.css_classes.contains(&"charging".to_string()));
    }

    #[test]
    fn test_validate_upower_battery_device() {
        // Only present devices of type 2 (Battery) or 3 (UPS) are valid batteries
        assert!(BatteryModule::is_valid_upower_battery(true, 2));
        assert!(BatteryModule::is_valid_upower_battery(true, 3));

        // Not present (e.g. desktop DisplayDevice or disconnected battery)
        assert!(!BatteryModule::is_valid_upower_battery(false, 2));
        assert!(!BatteryModule::is_valid_upower_battery(false, 3));

        // Line Power / AC (type 1) or Unknown (type 0)
        assert!(!BatteryModule::is_valid_upower_battery(true, 1));
        assert!(!BatteryModule::is_valid_upower_battery(true, 0));
        assert!(!BatteryModule::is_valid_upower_battery(false, 0));
    }
}

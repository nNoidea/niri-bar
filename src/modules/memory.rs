use gtk::Orientation;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::config::{AppConfig, MemoryConfig};
use crate::modules::{BarModule, ModuleCore, ModuleState};

pub struct MemoryModule {
    config: MemoryConfig,
    last: Arc<Mutex<(f64, f64)>>,
    core: ModuleCore,
}

impl MemoryModule {
    pub fn new(config: MemoryConfig) -> Self {
        let core = ModuleCore::new();
        let core_worker = core.clone();
        let cfg = config.clone();
        let last = Arc::new(Mutex::new((0.0, 0.0)));
        let last_worker = Arc::clone(&last);

        crate::runtime::spawn(async move {
            let mut last_used_tenth = -1i64;
            let mut logged_err = false;

            loop {
                if core_worker.is_stopped() {
                    break;
                }
                let reading = crate::runtime::spawn_blocking(Self::read_memory_static)
                    .await
                    .ok()
                    .flatten();

                Self::apply_reading(
                    &cfg,
                    &core_worker,
                    &last_worker,
                    &mut last_used_tenth,
                    &mut logged_err,
                    reading,
                );

                if core_worker.wait_timeout_async(Duration::from_secs(2)).await {
                    break;
                }
            }
        });

        Self { config, last, core }
    }

    pub(crate) fn parse_meminfo(content: &str) -> Option<(f64, f64)> {
        let mut total = 0.0;
        let mut avail = 0.0;

        for line in content.lines() {
            if line.starts_with("MemTotal:") {
                if let Some(val) = line.split_whitespace().nth(1).and_then(|v| v.parse::<f64>().ok()) {
                    total = val;
                }
            } else if line.starts_with("MemAvailable:") {
                if let Some(val) = line.split_whitespace().nth(1).and_then(|v| v.parse::<f64>().ok()) {
                    avail = val;
                }
            }
        }

        if total > 0.0 {
            // /proc/meminfo values are in KiB (1024 bytes).
            // Report GiB (1024^3) to match `free`, `btop`, GNOME, etc.
            let used_bytes = (total - avail) * 1024.0;
            let total_bytes = total * 1024.0;
            let used_gb = used_bytes / 1_073_741_824.0;
            let total_gb = total_bytes / 1_073_741_824.0;
            return Some((used_gb, total_gb));
        }
        None
    }

    fn read_memory_static() -> Option<(f64, f64)> {
        let content = fs::read_to_string("/proc/meminfo").ok()?;
        Self::parse_meminfo(&content)
    }

    pub(crate) fn apply_reading(
        config: &MemoryConfig,
        core: &ModuleCore,
        last: &Arc<Mutex<(f64, f64)>>,
        last_used_tenth: &mut i64,
        logged_err: &mut bool,
        reading: Option<(f64, f64)>,
    ) {
        match reading {
            Some((used_gb, total_gb)) if total_gb > 0.0 => {
                *logged_err = false;
                let used_tenth = (used_gb * 10.0).round() as i64;
                if used_tenth != *last_used_tenth {
                    *last_used_tenth = used_tenth;
                    *crate::util::lock(last) = (used_gb, total_gb);
                    core.broadcast(|orient| Self::format_state_static(config, used_gb, total_gb, orient));
                }
            }
            _ => {
                if !*logged_err {
                    *logged_err = true;
                    log_debug!("memory", "Failed to read or parse /proc/meminfo");
                }
                if *last_used_tenth != -2 {
                    *last_used_tenth = -2;
                    *crate::util::lock(last) = (0.0, 0.0);
                    core.broadcast(|_| Self::unavailable_state());
                }
            }
        }
    }

    fn unavailable_state() -> ModuleState {
        ModuleState {
            text: Some("—".to_string()),
            tooltip: Some("Memory unavailable".to_string()),
            css_classes: vec!["unavailable".to_string()],
        }
    }

    fn format_state_static(
        config: &MemoryConfig,
        used_gb: f64,
        total_gb: f64,
        _orientation: Orientation,
    ) -> ModuleState {
        let used_str = format!("{used_gb:.1}");
        let total_str = format!("{total_gb:.1}");
        let pct = if total_gb > 0.0 {
            (used_gb / total_gb) * 100.0
        } else {
            0.0
        };
        let pct_str = format!("{pct:.0}");

        let formatted = config
            .format
            .replace("%u", &used_str)
            .replace("%t", &total_str)
            .replace("%p", &pct_str);

        ModuleState {
            text: Some(formatted),
            tooltip: Some(format!("{used_gb:.1}G / {total_gb:.1}G ({pct:.0}%)")),
            css_classes: Vec::new(),
        }
    }
}

impl Drop for MemoryModule {
    fn drop(&mut self) {
        self.core.shutdown();
    }
}

impl BarModule for MemoryModule {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn config_matches(&self, cfg: &AppConfig) -> bool {
        self.config == cfg.memory
    }

    fn current_state(&self, orientation: Orientation) -> ModuleState {
        let (used, total) = *crate::util::lock(&self.last);
        if total <= 0.0 {
            return Self::unavailable_state();
        }
        Self::format_state_static(&self.config, used, total, orientation)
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
    fn test_memory_format() {
        let config = MemoryConfig::default();
        let state = MemoryModule::format_state_static(&config, 5.5, 16.0, Orientation::Vertical);
        assert_eq!(state.text.as_deref(), Some("󰍛\n5.5G"));
        assert_eq!(state.tooltip.as_deref(), Some("5.5G / 16.0G (34%)"));

        let custom_config = MemoryConfig {
            format: "RAM: %u/%t (%p%)".to_string(),
            ..Default::default()
        };
        let custom_state = MemoryModule::format_state_static(&custom_config, 5.5, 16.0, Orientation::Vertical);
        assert_eq!(custom_state.text.as_deref(), Some("RAM: 5.5/16.0 (34%)"));
    }

    #[test]
    fn test_memory_clickability() {
        let unclickable = MemoryModule::new(MemoryConfig::default());
        assert!(!unclickable.is_clickable());

        let clickable = MemoryModule::new(MemoryConfig {
            click: crate::config::ClickActions {
                on_click_left: Some("example-term -e top".to_string()),
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(clickable.is_clickable());
    }

    #[test]
    fn test_memory_current_state_uses_cached_last() {
        let m = MemoryModule::new(MemoryConfig::default());
        *crate::util::lock(&m.last) = (123.4, 999.0);
        let got = m.current_state(Orientation::Vertical);
        assert_eq!(got.text.as_deref(), Some("󰍛\n123.4G"));
        assert_eq!(got.tooltip.as_deref(), Some("123.4G / 999.0G (12%)"));
        m.shutdown();
    }

    #[test]
    fn test_parse_meminfo_and_unavailable_transition() {
        let sample = "MemTotal:       16777216 kB\nMemFree:         2097152 kB\nMemAvailable:    8388608 kB\n";
        let (used, total) = MemoryModule::parse_meminfo(sample).expect("valid meminfo");
        assert!((total - 16.0).abs() < 0.01);
        assert!((used - 8.0).abs() < 0.01);
        assert!(MemoryModule::parse_meminfo("Garbage\n").is_none());

        let cfg = MemoryConfig::default();
        let core = ModuleCore::new();
        let rx = core.subscribe(Orientation::Vertical);
        let last = Arc::new(Mutex::new((8.0, 16.0)));
        let mut last_tenth = 80i64;
        let mut logged_err = false;

        MemoryModule::apply_reading(&cfg, &core, &last, &mut last_tenth, &mut logged_err, None);
        assert_eq!(*crate::util::lock(&last), (0.0, 0.0));
        assert!(logged_err);
        let st = rx.try_recv().expect("must broadcast unavailable state");
        assert_eq!(st.text.as_deref(), Some("—"));
        assert!(st.css_classes.contains(&"unavailable".to_string()));
        // Repeated failure does not re-broadcast
        MemoryModule::apply_reading(&cfg, &core, &last, &mut last_tenth, &mut logged_err, None);
        assert!(rx.try_recv().is_err());
    }
}

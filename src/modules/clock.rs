use chrono::{Local, Timelike};
use gtk::Orientation;
use std::fmt::Write as _;
use std::time::Duration;

use crate::config::{AppConfig, ClockConfig};
use crate::modules::{BarModule, ModuleCore, ModuleState};

pub struct ClockModule {
    config: ClockConfig,
    core: ModuleCore,
}

/// True when `fmt` contains no invalid `chrono` strftime specifiers.
pub fn is_valid_strftime(fmt: &str) -> bool {
    !chrono::format::StrftimeItems::new(fmt).any(|item| matches!(item, chrono::format::Item::Error))
}

/// Format `now` using `fmt`, falling back safely instead of panicking on invalid specifiers.
pub fn format_time_safe(now: chrono::DateTime<chrono::Local>, fmt: &str, fallback: &str) -> String {
    let mut out = String::new();
    if write!(out, "{}", now.format(fmt)).is_ok() {
        return out;
    }
    log_warn!("clock", "Invalid clock format '{fmt}'; falling back");
    out.clear();
    if write!(out, "{}", now.format(fallback)).is_ok() {
        return out;
    }
    format!("{:02}:{:02}", now.hour(), now.minute())
}

/// Computes duration until the next second (when `per_second` is true) or minute
/// boundary, adding a 5ms pad so `Local::now()` has rolled into the new tick.
pub fn duration_until_next_tick(subsec_nanos: u32, second: u32, per_second: bool) -> Duration {
    let ms_into_sec = u64::from(subsec_nanos.min(999_999_999)) / 1_000_000;
    let secs_until = if per_second { 1 } else { u64::from(60 - second.min(59)) };
    Duration::from_millis(secs_until * 1000 - ms_into_sec + 5)
}

/// Whether either format shows something that changes within a minute, and so needs per-second
/// ticks instead of minute-aligned wakeups. Compares two rendered times rather than searching for
/// specifiers, so every spelling (`%-S`, `%.3f`, `%c`) is covered.
pub fn needs_per_second_tick(fmt_vert: &str, fmt_horiz: &str) -> bool {
    let at = |secs, nanos| chrono::DateTime::from_timestamp(secs, nanos).map(|t| t.with_timezone(&Local));
    let (Some(early), Some(late)) = (at(1_700_000_050, 111_111_111), at(1_700_000_083, 987_654_321)) else {
        return true;
    };
    [fmt_vert, fmt_horiz]
        .iter()
        .any(|fmt| format_time_safe(early, fmt, "") != format_time_safe(late, fmt, ""))
}

impl Drop for ClockModule {
    fn drop(&mut self) {
        self.core.shutdown();
    }
}

impl ClockModule {
    pub fn new(config: ClockConfig) -> Self {
        let core = ModuleCore::new();
        let core_worker = core.clone();
        let cfg = config.clone();
        let has_seconds = needs_per_second_tick(&cfg.format_vertical, &cfg.format_horizontal);

        crate::runtime::spawn(async move {
            let mut last_tick = 999;
            let mut sleep_rx = crate::dbus::subscribe_prepare_for_sleep();

            loop {
                if core_worker.is_stopped() {
                    break;
                }
                let now = Local::now();
                let cur_tick = if has_seconds { now.second() } else { now.minute() };

                if cur_tick != last_tick {
                    last_tick = cur_tick;
                    core_worker.broadcast(|orient| Self::format_state_with_config(&cfg, now, orient));
                }

                let wait = duration_until_next_tick(now.nanosecond(), now.second(), has_seconds);
                tokio::select! {
                    (stopped, notified) = core_worker.wait_or_notified_async(wait) => {
                        if stopped {
                            break;
                        }
                        if notified {
                            last_tick = 999;
                        }
                    }
                    sleep_res = sleep_rx.recv() => {
                        match sleep_res {
                            Ok(false) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                last_tick = 999;
                            }
                            Ok(true) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
                        }
                    }
                }
            }
        });

        Self { config, core }
    }

    fn format_state_with_config(
        config: &ClockConfig,
        now: chrono::DateTime<chrono::Local>,
        orientation: Orientation,
    ) -> ModuleState {
        let is_vertical = orientation == Orientation::Vertical;
        let defaults = ClockConfig::default();

        let text = if is_vertical {
            format_time_safe(now, &config.format_vertical, &defaults.format_vertical)
        } else {
            format_time_safe(now, &config.format_horizontal, &defaults.format_horizontal)
        };

        ModuleState {
            text: Some(text),
            tooltip: Some(format_time_safe(now, "%A, %d %B (%m) %Y, %H:%M", "%Y-%m-%d %H:%M")),
            css_classes: Vec::new(),
        }
    }

    fn format_now(&self, orientation: Orientation) -> ModuleState {
        Self::format_state_with_config(&self.config, Local::now(), orientation)
    }
}

impl BarModule for ClockModule {
    fn name(&self) -> &'static str {
        "clock"
    }

    fn config_matches(&self, cfg: &AppConfig) -> bool {
        self.config == cfg.clock
    }

    fn current_state(&self, orientation: Orientation) -> ModuleState {
        self.format_now(orientation)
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
    fn test_clock_format_orientation() {
        let config = ClockConfig {
            format_vertical: "%H\n%M".to_string(),
            format_horizontal: "%H:%M".to_string(),
            ..Default::default()
        };
        let clock = ClockModule::new(config);
        let vert_state = clock.current_state(Orientation::Vertical);
        assert!(vert_state.text.unwrap().contains('\n'));

        let horiz_state = clock.current_state(Orientation::Horizontal);
        assert!(horiz_state.text.unwrap().contains(':'));
        assert!(horiz_state.tooltip.unwrap().contains('('));
        clock.shutdown();
    }

    #[test]
    fn test_clock_clickability() {
        let mut config = ClockConfig {
            format_vertical: "%H:%M".to_string(),
            format_horizontal: "%H:%M".to_string(),
            ..Default::default()
        };
        let clock_non_clickable = ClockModule::new(config.clone());
        assert!(!clock_non_clickable.is_clickable());
        clock_non_clickable.shutdown();

        config.click.on_click_left = Some("gnome-calendar".to_string());
        let clock_clickable = ClockModule::new(config);
        assert!(clock_clickable.is_clickable());
        clock_clickable.shutdown();
    }

    #[test]
    fn test_needs_per_second_tick() {
        assert!(!needs_per_second_tick("%H:%M", "%a %d %b %H:%M"));
        assert!(!needs_per_second_tick("%H\n%M", "%H:%M"));
        assert!(needs_per_second_tick("%H:%M:%S", "%H:%M"));
        assert!(needs_per_second_tick("%H:%M", "%T"));
        assert!(needs_per_second_tick("%c", "%H:%M"));
        assert!(needs_per_second_tick("%H:%M", "%+"));
        assert!(needs_per_second_tick("%r", "%X"));
        for fmt in ["%-S", "%_S", "%.3f", "%3f", "%f", "%s"] {
            assert!(needs_per_second_tick(fmt, "%H:%M"), "{fmt} changes within a minute");
        }
        assert!(
            !needs_per_second_tick("%%S", "%H:%M"),
            "an escaped percent is literal text"
        );
    }

    #[test]
    fn test_duration_until_next_tick_aligns_to_boundary() {
        assert_eq!(
            duration_until_next_tick(250_000_000, 12, true),
            Duration::from_millis(755)
        );
        assert_eq!(
            duration_until_next_tick(500_000_000, 20, false),
            Duration::from_millis(39_505)
        );
        assert_eq!(duration_until_next_tick(0, 59, false), Duration::from_millis(1_005));
    }

    #[test]
    fn test_clock_notify_triggers_immediate_rebroadcast() {
        let clock = ClockModule::new(ClockConfig {
            format_vertical: "%H:%M".to_string(),
            format_horizontal: "%H:%M".to_string(),
            ..Default::default()
        });
        let rx = clock.subscribe(Orientation::Vertical);
        crate::runtime::handle().block_on(async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            while rx.try_recv().is_ok() {}

            clock.core().notify();
            let got = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await;
            assert!(
                matches!(got, Ok(Ok(state)) if state.text.is_some()),
                "ClockModule notify() must rebroadcast immediately even within the same minute"
            );
        });
        clock.shutdown();
    }

    #[test]
    fn test_is_valid_strftime() {
        assert!(is_valid_strftime("%H:%M\n%a\n%b\n%d/%m"));
        assert!(is_valid_strftime("%Y-%m-%d %H:%M:%S"));
        assert!(!is_valid_strftime("%Q"));
        assert!(!is_valid_strftime("%H:%"));
    }

    #[test]
    fn test_clock_invalid_format_does_not_panic() {
        let clock = ClockModule::new(ClockConfig {
            format_vertical: "%Q".to_string(),
            format_horizontal: "%H:%".to_string(),
            ..Default::default()
        });
        let vert = clock.current_state(Orientation::Vertical);
        let horiz = clock.current_state(Orientation::Horizontal);
        clock.shutdown();
        assert!(vert.text.as_deref().is_some_and(|t| !t.is_empty()));
        assert!(horiz.text.as_deref().is_some_and(|t| !t.is_empty()));
    }
}

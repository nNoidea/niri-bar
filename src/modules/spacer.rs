use crate::config::{AppConfig, SpacerConfig};
use crate::modules::{BarModule, ModuleCore, ModuleState};
use gtk::Orientation;

pub struct SpacerModule {
    config: SpacerConfig,
    core: ModuleCore,
}

impl Drop for SpacerModule {
    fn drop(&mut self) {
        self.core.shutdown();
    }
}

impl SpacerModule {
    pub fn new(config: SpacerConfig) -> Self {
        Self {
            config,
            core: ModuleCore::new(),
        }
    }
}

impl BarModule for SpacerModule {
    fn name(&self) -> &'static str {
        "spacer"
    }

    fn config_matches(&self, cfg: &AppConfig) -> bool {
        self.config == cfg.spacer
    }

    fn current_state(&self, _orientation: Orientation) -> ModuleState {
        ModuleState {
            text: None,
            tooltip: None,
            css_classes: Vec::new(),
        }
    }

    fn core(&self) -> &ModuleCore {
        &self.core
    }

    fn click_commands(&self) -> (Option<&str>, Option<&str>, Option<&str>) {
        self.config.click.commands()
    }
}

pub fn configure_spacer_button(button: &gtk::Button, size: i32, is_vertical: bool) {
    use gtk::prelude::*;
    if size <= 0 {
        button.set_visible(false);
        button.set_size_request(0, 0);
    } else {
        button.set_visible(true);
        if is_vertical {
            button.set_size_request(-1, size);
        } else {
            button.set_size_request(size, -1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::prelude::*;

    #[test]
    fn test_spacer_state_and_clickability() {
        let default_spacer = SpacerModule::new(SpacerConfig::default());
        assert_eq!(default_spacer.name(), "spacer");
        assert!(!default_spacer.is_clickable());

        let state = default_spacer.current_state(Orientation::Vertical);
        assert!(state.text.is_none());
        assert!(state.css_classes.is_empty());

        let clickable_spacer = SpacerModule::new(SpacerConfig {
            size: 20,
            click: crate::config::ClickActions {
                on_click_left: Some("echo clicked".into()),
                ..Default::default()
            },
        });
        assert!(clickable_spacer.is_clickable());
    }

    #[test]
    fn test_spacer_subscribe_and_shutdown() {
        let spacer = SpacerModule::new(SpacerConfig::default());
        let rx = spacer.subscribe(Orientation::Horizontal);
        assert!(!rx.is_closed());
        spacer.shutdown();
        assert!(spacer.core.is_stopped());
    }

    #[test]
    fn test_configure_spacer_button_visibility_and_sizing() {
        crate::util::run_gtk_test(|| {
            let button = gtk::Button::new();

            // When size <= 0: hidden
            configure_spacer_button(&button, 0, true);
            assert!(!button.is_visible());

            // When size > 0 and vertical: visible, height = size, width = -1
            configure_spacer_button(&button, 15, true);
            assert!(button.is_visible());
            assert_eq!((button.width_request(), button.height_request()), (-1, 15));

            // When size > 0 and horizontal: visible, width = size, height = -1
            configure_spacer_button(&button, 25, false);
            assert!(button.is_visible());
            assert_eq!((button.width_request(), button.height_request()), (25, -1));
        });
    }
}

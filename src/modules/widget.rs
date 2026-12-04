use glib::Propagation;
use gtk::prelude::*;
use gtk::{Button, Label, Orientation};
use std::sync::Arc;

use crate::modules::{BarModule, ModuleState, MouseButton, ScrollDirection};

fn update_button_cursor(button: &Button) {
    let is_disabled = button.has_css_class("no-pointer")
        || button.has_css_class("no-hover")
        || button.has_css_class("cursor-default")
        || (button.has_css_class("non-clickable")
            && !button.has_css_class("clickable")
            && !button.has_css_class("cursor-pointer"));

    if is_disabled {
        if button.cursor().is_some() {
            button.set_cursor_from_name(None);
        }
    } else if button.cursor().and_then(|c| c.name()).as_deref() != Some("pointer") {
        button.set_cursor_from_name(Some("pointer"));
    }
}

pub fn enable_hover_cursor(button: &Button) {
    update_button_cursor(button);
    let motion = gtk::EventControllerMotion::new();
    let btn_weak = button.downgrade();
    motion.connect_enter(move |_, _, _| {
        if let Some(btn) = btn_weak.upgrade() {
            update_button_cursor(&btn);
        }
    });
    button.add_controller(motion);
}

pub struct ModuleWidget {
    pub button: Button,
}

impl ModuleWidget {
    pub fn new(module: Arc<dyn BarModule>, orientation: Orientation) -> Self {
        let button = Button::new();
        button.set_has_frame(false);
        button.set_focusable(false);
        button.set_halign(gtk::Align::Fill);
        button.set_valign(gtk::Align::Center);
        button.set_hexpand(true);

        let label = Label::new(None);
        label.set_justify(gtk::Justification::Center);
        label.set_xalign(0.5);
        label.set_yalign(0.5);
        label.set_halign(gtk::Align::Center);
        label.set_valign(gtk::Align::Center);
        label.set_hexpand(true);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        button.set_child(Some(&label));

        if module.name() == "spacer" {
            label.set_visible(false);
        }

        button.add_css_class("module-item");
        button.add_css_class(&format!("module-{}", module.name()));
        if module.is_clickable() {
            button.add_css_class("clickable");
        } else {
            button.add_css_class("non-clickable");
        }

        enable_hover_cursor(&button);

        let initial = module.current_state(orientation);
        Self::apply_state(&button, &label, &initial, module.name(), orientation);

        // Subscribe to live updates
        let rx = module.subscribe(orientation);
        let rx_destroy = rx.clone();
        button.connect_destroy(move |_| {
            rx_destroy.close();
        });

        let label_weak = label.downgrade();
        let button_weak = button.downgrade();
        let module_name = module.name();

        glib::MainContext::default().spawn_local(async move {
            while let Ok(state) = rx.recv().await {
                let (Some(btn), Some(lbl)) = (button_weak.upgrade(), label_weak.upgrade()) else {
                    rx.close();
                    break;
                };
                Self::apply_state(&btn, &lbl, &state, module_name, orientation);
            }
        });

        // Mouse click bindings (handle every click press; GTK4 increments n_press for rapid clicks).
        let click = gtk::GestureClick::builder()
            .button(0)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let mod_click = Arc::clone(&module);
        click.connect_pressed(move |gesture, n_press, _, _| {
            if let Some(btn) = Self::map_button_press(n_press, gesture.current_button()) {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                mod_click.handle_click(btn);
            }
        });
        button.add_controller(click);

        if module.supports_scroll() {
            // Mouse scroll bindings (BOTH_AXES + DISCRETE so precision trackpads and mouse wheels
            // emit single discrete steps instead of dozens of micro-deltas per flick).
            let scroll = gtk::EventControllerScroll::new(
                gtk::EventControllerScrollFlags::BOTH_AXES | gtk::EventControllerScrollFlags::DISCRETE,
            );
            let mod_scroll = Arc::clone(&module);
            scroll.connect_scroll(move |_, dx, dy| {
                let delta = if dy != 0.0 { dy } else { dx };
                if delta < 0.0 {
                    mod_scroll.handle_scroll(ScrollDirection::Up);
                    Propagation::Stop
                } else if delta > 0.0 {
                    mod_scroll.handle_scroll(ScrollDirection::Down);
                    Propagation::Stop
                } else {
                    Propagation::Proceed
                }
            });
            button.add_controller(scroll);
        }

        Self { button }
    }

    pub fn map_button_press(n_press: i32, button_num: u32) -> Option<MouseButton> {
        if n_press <= 0 {
            return None;
        }
        match button_num {
            1 => Some(MouseButton::Left),
            2 => Some(MouseButton::Middle),
            3 => Some(MouseButton::Right),
            _ => None,
        }
    }

    pub fn format_label(text: Option<&str>, orientation: Orientation) -> String {
        match text {
            Some(txt) if !txt.is_empty() => {
                if orientation == Orientation::Horizontal {
                    txt.replace('\n', " ")
                } else {
                    txt.to_string()
                }
            }
            _ => String::new(),
        }
    }

    pub(crate) fn apply_state(
        button: &Button,
        label: &Label,
        state: &ModuleState,
        module_name: &str,
        orientation: Orientation,
    ) {
        let combined = Self::format_label(state.text.as_deref(), orientation);

        if label.text().as_str() != combined {
            label.set_text(&combined);
        }
        let show_content = !combined.is_empty();
        label.set_visible(module_name != "spacer" && show_content);
        if module_name != "spacer" {
            button.set_visible(show_content);
        }

        if button.tooltip_text().as_deref() != state.tooltip.as_deref() {
            button.set_tooltip_text(state.tooltip.as_deref());
        }

        let expected_module_class = format!("module-{module_name}");
        for old_cls in button.css_classes() {
            let s = old_cls.as_str();
            let keep_static = s == expected_module_class
                || matches!(
                    s,
                    "module-item"
                        | "button"
                        | "clickable"
                        | "non-clickable"
                        | "no-hover"
                        | "no-pointer"
                        | "cursor-default"
                        | "cursor-pointer"
                );
            if !keep_static && !state.css_classes.iter().any(|want| want == s) {
                button.remove_css_class(s);
            }
        }
        for cls in &state.css_classes {
            if !button.has_css_class(cls) {
                button.add_css_class(cls);
            }
        }
        update_button_cursor(button);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::ModuleCore;

    #[test]
    fn test_format_label_orientation_and_empty() {
        assert_eq!(
            ModuleWidget::format_label(Some("\n50%"), Orientation::Vertical),
            "\n50%"
        );
        assert_eq!(
            ModuleWidget::format_label(Some("\n50%"), Orientation::Horizontal),
            " 50%"
        );
        assert_eq!(
            ModuleWidget::format_label(Some("\nOn\nBT"), Orientation::Horizontal),
            " On BT"
        );
        assert_eq!(ModuleWidget::format_label(None, Orientation::Vertical), "");
        assert_eq!(ModuleWidget::format_label(Some(""), Orientation::Horizontal), "");
    }

    #[test]
    fn test_module_widget_apply_state_empty_hides_button() {
        crate::util::run_gtk_test(|| {
            let button = Button::new();
            let label = Label::new(None);
            button.set_child(Some(&label));

            let empty_state = ModuleState::default();
            ModuleWidget::apply_state(&button, &label, &empty_state, "brightness", Orientation::Vertical);
            assert!(!button.is_visible(), "Empty module button must be hidden");

            let populated_state = ModuleState {
                text: Some("50%".to_string()),
                ..Default::default()
            };
            ModuleWidget::apply_state(&button, &label, &populated_state, "brightness", Orientation::Vertical);
            assert!(button.is_visible(), "Populated module button must be visible");
        });
    }

    #[test]
    fn test_map_button_press_accepts_rapid_consecutive_clicks() {
        assert_eq!(ModuleWidget::map_button_press(1, 1), Some(MouseButton::Left));
        assert_eq!(ModuleWidget::map_button_press(2, 1), Some(MouseButton::Left));
        assert_eq!(ModuleWidget::map_button_press(3, 1), Some(MouseButton::Left));
        assert_eq!(ModuleWidget::map_button_press(4, 1), Some(MouseButton::Left));
        assert_eq!(ModuleWidget::map_button_press(1, 2), Some(MouseButton::Middle));
        assert_eq!(ModuleWidget::map_button_press(2, 2), Some(MouseButton::Middle));
        assert_eq!(ModuleWidget::map_button_press(1, 3), Some(MouseButton::Right));
        assert_eq!(ModuleWidget::map_button_press(2, 3), Some(MouseButton::Right));
        assert_eq!(ModuleWidget::map_button_press(0, 1), None);
        assert_eq!(ModuleWidget::map_button_press(-1, 1), None);
        assert_eq!(ModuleWidget::map_button_press(1, 4), None);
    }

    #[test]
    fn test_module_widget_scroll_controller_only_attached_when_supported() {
        crate::util::run_gtk_test(|| {
            let vol_module: Arc<dyn BarModule> = Arc::new(crate::modules::volume::VolumeModule::new(
                crate::config::VolumeConfig::default(),
            ));
            let vol_btn = ModuleWidget::new(vol_module, Orientation::Vertical).button;
            let vol_controllers = vol_btn.observe_controllers();
            let mut found_scroll = false;
            for i in 0..vol_controllers.n_items() {
                if let Some(ctrl) = vol_controllers
                    .item(i)
                    .and_then(|o| o.downcast::<gtk::EventControllerScroll>().ok())
                {
                    let flags = ctrl.flags();
                    assert!(flags.contains(gtk::EventControllerScrollFlags::DISCRETE));
                    assert!(flags.contains(gtk::EventControllerScrollFlags::BOTH_AXES));
                    found_scroll = true;
                    break;
                }
            }
            assert!(found_scroll, "Scrolling module must attach EventControllerScroll");

            let non_scroll: Arc<dyn BarModule> = Arc::new(DummyModule {
                core: ModuleCore::new(),
            });
            let ns_btn = ModuleWidget::new(non_scroll, Orientation::Vertical).button;
            let ns_controllers = ns_btn.observe_controllers();
            for i in 0..ns_controllers.n_items() {
                assert!(
                    !ns_controllers.item(i).unwrap().is::<gtk::EventControllerScroll>(),
                    "Non-scrolling module must not attach EventControllerScroll"
                );
            }
        });
    }

    #[test]
    fn test_enable_hover_cursor_no_ref_cycle() {
        crate::util::run_gtk_test(|| {
            use std::cell::Cell;
            use std::rc::Rc;

            let destroyed = Rc::new(Cell::new(false));
            let win = gtk::Window::new();
            let bx = gtk::Box::new(Orientation::Horizontal, 0);
            let btn = Button::new();
            enable_hover_cursor(&btn);

            let d_flag = Rc::clone(&destroyed);
            btn.connect_destroy(move |_| d_flag.set(true));

            bx.append(&btn);
            win.set_child(Some(&bx));
            win.set_visible(true);

            drop(btn);
            drop(bx);
            win.close();
            drop(win);

            let ctx = glib::MainContext::default();
            while ctx.pending() {
                ctx.iteration(false);
            }

            assert!(
                destroyed.get(),
                "Button with enable_hover_cursor must emit destroy on window close without a reference cycle"
            );
        });
    }

    struct DummyModule {
        core: ModuleCore,
    }

    impl BarModule for DummyModule {
        fn name(&self) -> &'static str {
            "dummy"
        }
        fn current_state(&self, _orientation: Orientation) -> ModuleState {
            ModuleState {
                text: Some("ok".to_string()),
                ..Default::default()
            }
        }
        fn core(&self) -> &ModuleCore {
            &self.core
        }
    }

    #[test]
    fn test_module_widget_destroys_and_unsubscribes_on_window_close() {
        crate::util::run_gtk_test(|| {
            use std::cell::Cell;
            use std::rc::Rc;

            let module = Arc::new(DummyModule {
                core: ModuleCore::new(),
            });
            let widget = ModuleWidget::new(Arc::clone(&module) as Arc<dyn BarModule>, Orientation::Vertical);
            let btn = widget.button;

            assert_eq!(module.core.subscriber_count(), 1);

            let destroyed = Rc::new(Cell::new(false));
            let d_flag = Rc::clone(&destroyed);
            btn.connect_destroy(move |_| d_flag.set(true));

            let win = gtk::Window::new();
            win.set_child(Some(&btn));
            win.set_visible(true);
            drop(btn);
            win.close();
            drop(win);

            let ctx = glib::MainContext::default();
            for _ in 0..10 {
                while ctx.pending() {
                    ctx.iteration(false);
                }
            }

            assert!(
                destroyed.get(),
                "ModuleWidget button must emit destroy when its bar window closes"
            );
            assert_eq!(
                module.core.subscriber_count(),
                0,
                "ModuleWidget subscriber channel must close when widget is destroyed"
            );
        });
    }

    #[test]
    fn test_module_widget_apply_state_diffs_css_classes() {
        crate::util::run_gtk_test(|| {
            let button = Button::new();
            let label = Label::new(None);
            button.set_child(Some(&label));
            button.add_css_class("module-item");
            button.add_css_class("module-clock");
            button.add_css_class("clickable");

            let s1 = ModuleState {
                text: Some("a".into()),
                css_classes: vec!["one".into(), "shared".into()],
                ..Default::default()
            };
            ModuleWidget::apply_state(&button, &label, &s1, "clock", Orientation::Vertical);
            assert!(button.has_css_class("one"));
            assert!(button.has_css_class("shared"));
            assert!(button.has_css_class("clickable"));

            let s2 = ModuleState {
                text: Some("b".into()),
                css_classes: vec!["shared".into(), "two".into()],
                ..Default::default()
            };
            ModuleWidget::apply_state(&button, &label, &s2, "clock", Orientation::Vertical);
            assert!(!button.has_css_class("one"));
            assert!(button.has_css_class("shared"));
            assert!(button.has_css_class("two"));
            assert!(button.has_css_class("clickable"));
        });
    }
}

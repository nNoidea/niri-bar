use gdk::prelude::*;
use gtk::prelude::*;
use gtk::{Button, Window};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use super::state::{decide_hover_target, DragController};
use crate::niri::output_match::detect_monitor_output;
use crate::niri::state::AppState;

thread_local! {
    /// Main-thread-only overlay windows (`gtk::Window` is `!Send`).
    static DRAG_OVERS: RefCell<Vec<Window>> = const { RefCell::new(Vec::new()) };
}

pub fn close_overlay_windows() {
    let windows: Vec<Window> = DRAG_OVERS.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
    for w in windows {
        w.close();
    }
}

/// Cancel any active drag and tear down GTK overlays and cursors together.
pub fn cancel_and_cleanup_drag(drag: &DragController, source_button: Option<&Button>) {
    drag.cancel_active();
    reset_all_cursors_and_overlay(source_button);
}

/// Handle `GestureDrag::drag_end` on a taskbar source button.
pub fn handle_source_gesture_end(
    drag: &DragController,
    state: &Mutex<AppState>,
    window_id: u64,
    sequence_cancelled: bool,
    source_button: Option<&Button>,
    update_tx: &async_channel::Sender<()>,
) -> bool {
    if sequence_cancelled && drag.is_actively_dragging(window_id) {
        return false;
    }
    reset_all_cursors_and_overlay(source_button);
    drag.finish_drag(window_id, state, !sequence_cancelled);
    crate::util::nudge(update_tx);
    true
}

fn complete_overlay_drag(
    drag: &DragController,
    state: &Mutex<AppState>,
    wid: u64,
    source_btn: &Button,
    tx: &async_channel::Sender<()>,
) {
    // Overlay exists only mid-drag: never click-to-focus.
    if drag.finish_drag(wid, state, false) {
        reset_all_cursors_and_overlay(Some(source_btn));
        crate::util::nudge(tx);
    }
}

/// Spawn fullscreen transparent layer-shell overlays on every monitor so a
/// drag is tracked (and can be cancelled/dropped) outside the source button.
/// Must run on the GTK main thread.
pub fn spawn_monitor_overlays(
    drag: &Arc<DragController>,
    state: &Arc<Mutex<AppState>>,
    update_tx: &async_channel::Sender<()>,
    window_id: u64,
    source_button: &Button,
) {
    // Never stack overlays from overlapping drags; one set per drag.
    close_overlay_windows();
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let last_pos: Rc<Cell<Option<(i32, i32)>>> = Rc::new(Cell::new(None));
    let last_target: Rc<RefCell<Option<Option<String>>>> = Rc::new(RefCell::new(None));

    for mon in crate::monitor::display_monitors(&display) {
        let overlay = Window::new();
        overlay.add_css_class("drag-overlay");
        crate::layer_shell::setup_overlay_window(&overlay, Some(&mon));

        let drag_motion = Arc::clone(drag);
        let state_overlay = Arc::clone(state);
        let tx_overlay = update_tx.clone();
        let last_pos_m = Rc::clone(&last_pos);
        let last_target_m = Rc::clone(&last_target);

        let motion = gtk::EventControllerMotion::new();
        motion.connect_motion(move |_, ox, oy| {
            // Snapshot drag source BEFORE locking state (fixed lock ordering).
            let Some(src_out) = drag_motion.overlay_drag_source(window_id) else {
                return;
            };

            let (cur_gx, cur_gy, hover) = {
                let st = crate::util::lock(&state_overlay);
                let hover = detect_monitor_output(&mon, &st.outputs);
                let (gx, gy) = hover
                    .as_ref()
                    .and_then(|name| st.outputs.get(name))
                    .and_then(|o| o.logical.as_ref())
                    .map_or((ox, oy), |l| (f64::from(l.x) + ox, f64::from(l.y) + oy));
                (gx, gy, hover)
            };

            let (_, new_target) = decide_hover_target(hover, &src_out);
            let px = cur_gx.round() as i32;
            let py = cur_gy.round() as i32;
            let target_changed = {
                let mut prev = last_target_m.borrow_mut();
                if prev.as_ref() != Some(&new_target) {
                    *prev = Some(new_target.clone());
                    true
                } else {
                    false
                }
            };
            let moved_enough = match last_pos_m.get() {
                Some((lx, ly)) => (px - lx).abs() >= 2 || (py - ly).abs() >= 2,
                None => true,
            };
            if !target_changed && !moved_enough {
                return;
            }
            last_pos_m.set(Some((px, py)));
            drag_motion.store_position(window_id, cur_gx, cur_gy, new_target);
            crate::util::nudge(&tx_overlay);
        });
        overlay.add_controller(motion);

        let drag_legacy = Arc::clone(drag);
        let state_legacy = Arc::clone(state);
        let b_legacy = source_button.clone();
        let tx_legacy = update_tx.clone();
        let legacy = gtk::EventControllerLegacy::new();
        legacy.set_propagation_phase(gtk::PropagationPhase::Capture);
        legacy.connect_event(move |_, event| {
            if matches!(
                event.event_type(),
                gdk::EventType::ButtonRelease | gdk::EventType::ButtonPress
            ) {
                complete_overlay_drag(&drag_legacy, &state_legacy, window_id, &b_legacy, &tx_legacy);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        overlay.add_controller(legacy);

        let drag_rel = Arc::clone(drag);
        let state_rel = Arc::clone(state);
        let b_rel = source_button.clone();
        let tx_rel = update_tx.clone();
        let drag_unpaired = Arc::clone(drag);
        let state_unpaired = Arc::clone(state);
        let b_unpaired = source_button.clone();
        let tx_unpaired = update_tx.clone();

        let click = gtk::GestureClick::builder()
            .button(0)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        click.connect_released(move |_, _, _, _| {
            complete_overlay_drag(&drag_rel, &state_rel, window_id, &b_rel, &tx_rel)
        });
        click.connect_unpaired_release(move |_, _, _, _, _| {
            complete_overlay_drag(&drag_unpaired, &state_unpaired, window_id, &b_unpaired, &tx_unpaired)
        });
        overlay.add_controller(click);

        let drag_esc = Arc::clone(drag);
        let b_overlay_esc = source_button.clone();
        let tx_overlay_esc = update_tx.clone();

        let key_ctrl = gtk::EventControllerKey::new();
        key_ctrl.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gdk::Key::Escape && drag_esc.cancel_if_matching(window_id) {
                reset_all_cursors_and_overlay(Some(&b_overlay_esc));
                crate::util::nudge(&tx_overlay_esc);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        overlay.add_controller(key_ctrl);

        overlay.set_visible(true);
        gtk::prelude::WidgetExt::realize(&overlay);
        DRAG_OVERS.with(|cell| cell.borrow_mut().push(overlay));
    }
}

/// Scale an existing `gdk::Texture` to an exact square `(size, size)` logical
/// cursor texture so HiDPI (`scale_factor >= 2`) button textures are not
/// rendered oversized by `gdk::Cursor::from_texture`.
fn scale_texture_to_square(texture: &gdk::Texture, size: i32) -> Option<gdk::Texture> {
    if size <= 0 {
        return None;
    }
    let w = texture.width();
    let h = texture.height();
    if w <= 0 || h <= 0 {
        return None;
    }
    if w == size && h == size {
        return Some(texture.clone());
    }

    let src_stride = cairo::Format::ARgb32.stride_for_width(w as u32).ok()? as usize;
    let src_len = src_stride.checked_mul(h as usize)?;
    let mut src_bytes = vec![0u8; src_len];
    texture.download(&mut src_bytes, src_stride);

    let src_surface =
        cairo::ImageSurface::create_for_data(src_bytes, cairo::Format::ARgb32, w, h, src_stride as i32).ok()?;
    let dst_surface = cairo::ImageSurface::create(cairo::Format::ARgb32, size, size).ok()?;
    {
        let cr = cairo::Context::new(&dst_surface).ok()?;
        cr.scale(f64::from(size) / f64::from(w), f64::from(size) / f64::from(h));
        cr.set_source_surface(&src_surface, 0.0, 0.0).ok()?;
        cr.source().set_filter(cairo::Filter::Bilinear);
        cr.paint().ok()?;
    }
    dst_surface.flush();
    let dst_stride = dst_surface.stride() as usize;
    let dst_data = dst_surface.take_data().ok()?;
    let bytes = glib::Bytes::from(&*dst_data);
    Some(gdk::MemoryTexture::new(size, size, gdk::MemoryFormat::B8g8r8a8Premultiplied, &bytes, dst_stride).upcast())
}

pub(crate) fn set_widget_and_surface_cursor(widget: &impl WidgetExt, cursor: Option<&gdk::Cursor>) {
    widget.set_cursor(cursor);
    if let Some(native) = widget.native() {
        if let Some(surface) = native.surface() {
            surface.set_cursor(cursor);
        }
    }
}

fn apply_cursor_to_windows(cursor: Option<&gdk::Cursor>, apply_to_source: Option<&Button>) {
    let mut seen: Vec<gtk::Widget> = Vec::new();
    for widget in gtk::Window::list_toplevels() {
        let w_ref = widget.upcast::<gtk::Widget>();
        set_widget_and_surface_cursor(&w_ref, cursor);
        seen.push(w_ref);
    }
    let overlays: Vec<Window> = DRAG_OVERS.with(|cell| cell.borrow().clone());
    for win in overlays {
        let w_ref: &gtk::Widget = win.upcast_ref();
        if !seen.contains(w_ref) {
            set_widget_and_surface_cursor(&win, cursor);
        }
    }
    if let Some(b) = apply_to_source {
        set_widget_and_surface_cursor(b, cursor);
    }
}

pub fn apply_drag_cursor_globally(size: i32, source_button: Option<&Button>) {
    let size = if size <= 0 { 20 } else { size };
    let texture_opt = source_button
        .and_then(|b| b.child())
        .and_then(|c| c.downcast::<gtk::Image>().ok())
        .and_then(|img| img.paintable())
        .and_then(|p| p.downcast::<gdk::Texture>().ok())
        .and_then(|tex| scale_texture_to_square(&tex, size));

    if let Some(texture) = texture_opt {
        if let Some(display) = gdk::Display::default() {
            let cursor = gdk::Cursor::from_texture(&texture, texture.width() / 2, texture.height() / 2, None);
            apply_cursor_to_windows(Some(&cursor), source_button);
            display.flush();
        }
    }
}

pub fn reset_all_cursors_and_overlay(source_button: Option<&Button>) {
    apply_cursor_to_windows(None, None);
    close_overlay_windows();

    if let Some(b) = source_button {
        b.remove_css_class("is-dragging");
        b.remove_css_class("drag-placeholder");
        b.remove_css_class("drag-source-away");
        b.set_cursor_from_name(Some("pointer"));
    }

    if let Some(display) = gdk::Display::default() {
        display.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::niri::drag::state::{test_drag_fixture, GlobalDragState};

    #[test]
    fn test_drag_cursor_applied_to_surfaces_and_reset() {
        crate::util::run_gtk_test(|| {
            struct Teardown;
            impl Drop for Teardown {
                fn drop(&mut self) {
                    reset_all_cursors_and_overlay(None);
                }
            }
            let _guard = Teardown;

            let win = Window::new();
            win.set_visible(true);
            gtk::prelude::WidgetExt::realize(&win);

            let native = win.native().expect("Window must have a native");
            let surface = native.surface().expect("Window must have a native surface");
            assert!(surface.cursor().is_none(), "Initial surface cursor must be None");

            let source_btn = Button::new();
            source_btn.set_cursor_from_name(Some("pointer"));
            let pb = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 24, 24).unwrap();
            let texture = gdk::Texture::for_pixbuf(&pb);
            let img = gtk::Image::from_paintable(Some(&texture));
            source_btn.set_child(Some(&img));
            win.set_child(Some(&source_btn));

            apply_drag_cursor_globally(24, Some(&source_btn));

            assert!(win.cursor().is_some(), "Window widget cursor must be set");
            assert!(
                surface.cursor().is_some(),
                "GDK surface cursor must be set to the drag icon"
            );
            assert!(source_btn.cursor().is_some(), "Source button widget cursor must be set");

            reset_all_cursors_and_overlay(Some(&source_btn));

            assert!(
                surface.cursor().is_none(),
                "GDK surface cursor must be None after reset"
            );
            assert!(win.cursor().is_none(), "Window widget cursor must be None after reset");
            assert_eq!(
                source_btn.cursor().map(|c| c.name().map(|n| n.to_string())),
                Some(Some("pointer".to_string())),
                "Source button cursor must be restored to pointer after reset"
            );
        });
    }

    #[test]
    fn test_create_surface_from_pixbuf_with_scale() {
        crate::util::run_gtk_test(|| {
            let pb = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 64, 64).unwrap();
            let texture = gdk::Texture::for_pixbuf(&pb);
            assert_eq!(texture.width(), 64);
            assert_eq!(texture.height(), 64);

            let cursor = gdk::Cursor::from_texture(&texture, 32, 32, None);
            assert_eq!(cursor.hotspot_x(), 32);
            assert_eq!(cursor.hotspot_y(), 32);

            let img = gtk::Image::from_paintable(Some(&texture));
            assert_eq!(img.storage_type(), gtk::ImageType::Paintable);
        });
    }

    #[test]
    fn test_source_gesture_end_preserves_active_drag_on_overlay_handoff() {
        crate::util::run_gtk_test(|| {
            let btn = Button::new();
            btn.add_css_class("is-dragging");
            let (tx, _rx) = async_channel::unbounded();
            let drag = DragController::new();
            let state = Mutex::new(AppState::default());

            drag.set_for_test(Some(GlobalDragState {
                window_id: 77,
                is_dragging: true,
                ..test_drag_fixture()
            }));
            let ended = handle_source_gesture_end(&drag, &state, 77, true, Some(&btn), &tx);
            assert!(!ended);
            assert_eq!(drag.active_window_id(), Some(77));
            assert!(btn.has_css_class("is-dragging"));

            drag.set_for_test(Some(GlobalDragState {
                window_id: 77,
                is_dragging: false,
                ..test_drag_fixture()
            }));
            let ended_pre_drag = handle_source_gesture_end(&drag, &state, 77, true, Some(&btn), &tx);
            assert!(ended_pre_drag);
            assert_eq!(drag.active_window_id(), None);
            assert!(!btn.has_css_class("is-dragging"));

            drag.set_for_test(Some(GlobalDragState {
                window_id: 77,
                is_dragging: false,
                ..test_drag_fixture()
            }));
            let ended_click = handle_source_gesture_end(&drag, &state, 77, false, Some(&btn), &tx);
            assert!(ended_click);
            assert_eq!(drag.active_window_id(), None);

            btn.add_css_class("is-dragging");
            drag.set_for_test(Some(GlobalDragState {
                window_id: 77,
                is_dragging: true,
                current_target_slot: 2,
                source_index: 0,
                ..test_drag_fixture()
            }));
            let ended_local = handle_source_gesture_end(&drag, &state, 77, false, Some(&btn), &tx);
            assert!(ended_local);
            assert_eq!(drag.active_window_id(), None);
            assert!(!btn.has_css_class("is-dragging"));
        });
    }

    #[test]
    fn test_overlay_creation_and_escape_teardown() {
        crate::util::run_gtk_test(|| {
            struct DragGuard;
            impl Drop for DragGuard {
                fn drop(&mut self) {
                    close_overlay_windows();
                }
            }
            let _guard = DragGuard;

            let drag = Arc::new(DragController::new());
            let state = Arc::new(Mutex::new(AppState::default()));
            let (tx, _rx) = async_channel::unbounded();
            let source_btn = Button::new();
            source_btn.add_css_class("is-dragging");
            let pixels = glib::Bytes::from_static(&[0xff; 32 * 32 * 4]);
            let icon = gdk::MemoryTexture::new(32, 32, gdk::MemoryFormat::R8g8b8a8, &pixels, 32 * 4);
            source_btn.set_child(Some(&gtk::Image::from_paintable(Some(&icon))));

            drag.set_for_test(Some(GlobalDragState {
                window_id: 99,
                is_dragging: true,
                ..test_drag_fixture()
            }));

            spawn_monitor_overlays(&drag, &state, &tx, 99, &source_btn);

            let overlay_count = DRAG_OVERS.with(|cell| cell.borrow().len());
            assert!(
                overlay_count > 0,
                "Expected at least one overlay window spawned across monitors"
            );

            DRAG_OVERS.with(|cell| {
                let windows = cell.borrow();
                let overlay = &windows[0];
                let controllers = overlay.observe_controllers();
                let mut has_motion = false;
                let mut has_legacy = false;
                let mut has_click = false;
                let mut has_key = false;

                for i in 0..controllers.n_items() {
                    let ctrl = controllers.item(i).unwrap();
                    if ctrl.is::<gtk::EventControllerMotion>() {
                        has_motion = true;
                    } else if let Some(legacy) = ctrl.downcast_ref::<gtk::EventControllerLegacy>() {
                        if legacy.propagation_phase() == gtk::PropagationPhase::Capture {
                            has_legacy = true;
                        }
                    } else if let Some(click) = ctrl.downcast_ref::<gtk::GestureClick>() {
                        if click.button() == 0 && click.propagation_phase() == gtk::PropagationPhase::Capture {
                            has_click = true;
                        }
                    } else if ctrl.is::<gtk::EventControllerKey>() {
                        has_key = true;
                    }
                }

                assert!(has_motion);
                assert!(has_legacy);
                assert!(has_click);
                assert!(has_key);
                if crate::layer_shell::is_available() {
                    use crate::layer_shell::LayerShell;
                    assert_eq!(overlay.keyboard_mode(), crate::layer_shell::KeyboardMode::Exclusive);
                }
            });

            apply_drag_cursor_globally(24, Some(&source_btn));
            DRAG_OVERS.with(|cell| {
                let windows = cell.borrow();
                let overlay = &windows[0];
                assert!(overlay.cursor().is_some());
                if let Some(native) = overlay.native() {
                    if let Some(surface) = native.surface() {
                        assert!(surface.cursor().is_some());
                    }
                }
            });

            close_overlay_windows();
            let remaining = DRAG_OVERS.with(|cell| cell.borrow().len());
            assert_eq!(remaining, 0);
        });
    }

    #[test]
    fn test_drag_cursor_downsamples_hidpi_button_texture() {
        crate::util::run_gtk_test(|| {
            struct Teardown;
            impl Drop for Teardown {
                fn drop(&mut self) {
                    reset_all_cursors_and_overlay(None);
                }
            }
            let _guard = Teardown;

            let win = Window::new();
            let source_btn = Button::new();
            let pb = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 48, 48).unwrap();
            pb.fill(0xE020_10FF);
            let texture = gdk::Texture::for_pixbuf(&pb);
            let img = gtk::Image::from_paintable(Some(&texture));
            source_btn.set_child(Some(&img));
            win.set_child(Some(&source_btn));
            win.set_visible(true);
            gtk::prelude::WidgetExt::realize(&win);

            apply_drag_cursor_globally(24, Some(&source_btn));

            let cursor = source_btn.cursor().expect("Drag cursor must be set");
            assert_eq!((cursor.hotspot_x(), cursor.hotspot_y()), (12, 12));
            if let Some(tex) = cursor.texture() {
                assert_eq!((tex.width(), tex.height()), (24, 24));
                let mut bgra = vec![0u8; 24 * 24 * 4];
                tex.download(&mut bgra, 24 * 4);
                let idx = (12 * 24 + 12) * 4;
                assert_eq!(&bgra[idx..idx + 4], &[0x10, 0x20, 0xE0, 0xFF]);
            }
            win.close();
        });
    }

    #[test]
    fn test_set_widget_and_surface_cursor_updates_cursor() {
        crate::util::run_gtk_test(|| {
            let win = Window::new();
            let pb = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 8, 8).unwrap();
            let tex = gdk::Texture::for_pixbuf(&pb);
            let cursor = gdk::Cursor::from_texture(&tex, 4, 4, None);
            set_widget_and_surface_cursor(&win, Some(&cursor));
            assert!(win.cursor().is_some());
            set_widget_and_surface_cursor(&win, None);
            assert!(win.cursor().is_none());
            win.close();
        });
    }
}

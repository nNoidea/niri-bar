use std::collections::HashMap;
use std::sync::Mutex;

use crate::niri::drag::DragController;
use crate::niri::model::{Event, OutputInfo, WindowInfo, WorkspaceInfo};

#[derive(Default, Debug, Clone)]
pub struct AppState {
    pub outputs: HashMap<String, OutputInfo>,
    pub windows: Vec<WindowInfo>,
    pub workspaces: Vec<WorkspaceInfo>,
}

impl AppState {
    fn activate_workspace(&mut self, id: u64, focused: bool) {
        let ws_output = self
            .workspaces
            .iter()
            .find(|ws| ws.id == id)
            .and_then(|ws| ws.output.clone());
        for ws in &mut self.workspaces {
            if ws.id == id {
                ws.is_active = true;
                if focused {
                    ws.is_focused = true;
                }
            } else {
                if ws_output.is_some() && ws.output == ws_output {
                    ws.is_active = false;
                }
                if focused {
                    ws.is_focused = false;
                }
            }
        }
    }

    /// Apply a Niri IPC event to the in-memory state.
    ///
    /// Returns `true` if the state was updated and listeners should be nudged.
    pub fn apply_event(&mut self, event: Event) -> bool {
        match event {
            Event::WorkspacesChanged { workspaces } => {
                self.workspaces = workspaces;
            }
            Event::WorkspaceActivated { id, focused } => {
                self.activate_workspace(id, focused);
            }
            Event::OutputsChanged { outputs } => {
                if let Some(outs) = outputs.filter(|o| !o.is_empty()) {
                    self.outputs = outs;
                } else {
                    return false;
                }
            }
            Event::WindowsChanged { windows } => {
                self.windows = windows;
            }
            Event::WindowOpenedOrChanged { window } => {
                if window.is_focused {
                    for w in &mut self.windows {
                        w.is_focused = w.id == window.id;
                    }
                    if let Some(ws_id) = window.workspace_id {
                        self.activate_workspace(ws_id, true);
                    }
                }
                if let Some(idx) = self.windows.iter().position(|w| w.id == window.id) {
                    self.windows[idx] = window;
                } else {
                    self.windows.push(window);
                }
            }
            Event::WindowClosed { id } => {
                self.windows.retain(|w| w.id != id);
            }
            Event::WindowFocusChanged { id } => {
                for w in &mut self.windows {
                    w.is_focused = id == Some(w.id);
                }
                if let Some(win_id) = id {
                    if let Some(ws_id) = self
                        .windows
                        .iter()
                        .find(|w| w.id == win_id)
                        .and_then(|w| w.workspace_id)
                    {
                        self.activate_workspace(ws_id, true);
                    }
                }
            }
            Event::WorkspaceActiveWindowChanged { .. } | Event::ConfigLoaded { .. } | Event::Other => return false,
            Event::WindowLayoutsChanged { changes } => {
                for (win_id, layout) in changes {
                    if let Some(w) = self.windows.iter_mut().find(|w| w.id == win_id) {
                        w.layout = Some(layout);
                    }
                }
            }
        }
        true
    }

    pub fn apply_outputs_snapshot(&mut self, outputs: HashMap<String, OutputInfo>) -> bool {
        if outputs.is_empty() {
            return false;
        }
        self.outputs = outputs;
        true
    }
}

/// Apply an IPC event to `state` and cancel any matching drag on `WindowClosed`.
/// Cancelling outside the `state` lock keeps `AppState` and `DragController` locks disjoint.
pub(crate) fn apply_state_event_with_drag(state: &Mutex<AppState>, drag: &DragController, event: Event) -> bool {
    if let Event::WindowClosed { id } = &event {
        drag.cancel_window(*id);
    }
    crate::util::lock(state).apply_event(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::niri::model::{LogicalOutput, WindowLayout};

    #[test]
    fn test_app_state_window_lifecycle_events() {
        let mut state = AppState {
            workspaces: vec![
                WorkspaceInfo {
                    id: 1,
                    idx: 1,
                    output: Some("eDP-1".to_string()),
                    is_active: true,
                    is_focused: true,
                },
                WorkspaceInfo {
                    id: 2,
                    idx: 1,
                    output: Some("DP-1".to_string()),
                    is_active: true,
                    is_focused: false,
                },
            ],
            ..Default::default()
        };

        let win1 = WindowInfo {
            id: 100,
            title: Some("Example Browser".to_string()),
            app_id: Some("org.example.Browser".to_string()),
            pid: None,
            workspace_id: Some(1),
            is_focused: true,
            layout: Some(WindowLayout {
                pos_in_scrolling_layout: Some((0, 0)),
            }),
        };
        assert!(state.apply_event(Event::WindowOpenedOrChanged { window: win1 }));
        assert_eq!(state.windows.len(), 1);
        assert!(state.windows[0].is_focused);

        let win2 = WindowInfo {
            id: 200,
            title: Some("Example Terminal".to_string()),
            app_id: Some("org.example.Terminal".to_string()),
            pid: None,
            workspace_id: Some(2),
            is_focused: true,
            layout: Some(WindowLayout {
                pos_in_scrolling_layout: Some((1, 0)),
            }),
        };
        assert!(state.apply_event(Event::WindowOpenedOrChanged { window: win2 }));
        assert_eq!(state.windows.len(), 2);
        assert!(!state.windows[0].is_focused);
        assert!(state.windows[1].is_focused);

        assert!(state.apply_event(Event::WindowFocusChanged { id: Some(100) }));
        assert!(state.windows[0].is_focused);
        assert!(!state.windows[1].is_focused);
        assert!(state.workspaces[0].is_focused);
        assert!(!state.workspaces[1].is_focused);

        assert!(state.apply_event(Event::WindowLayoutsChanged {
            changes: vec![(
                200,
                WindowLayout {
                    pos_in_scrolling_layout: Some((3, 0))
                }
            )],
        }));
        assert_eq!(
            state.windows[1].layout.as_ref().and_then(|l| l.pos_in_scrolling_layout),
            Some((3, 0))
        );

        assert!(state.apply_event(Event::WindowClosed { id: 100 }));
        assert_eq!(state.windows.len(), 1);
        assert_eq!(state.windows[0].id, 200);

        assert!(!state.apply_event(Event::Other));
    }

    #[test]
    fn test_app_state_workspace_activation() {
        let mut state = AppState {
            workspaces: vec![
                WorkspaceInfo {
                    id: 1,
                    idx: 1,
                    output: Some("eDP-1".to_string()),
                    is_active: true,
                    is_focused: true,
                },
                WorkspaceInfo {
                    id: 2,
                    idx: 2,
                    output: Some("eDP-1".to_string()),
                    is_active: false,
                    is_focused: false,
                },
                WorkspaceInfo {
                    id: 3,
                    idx: 1,
                    output: Some("DP-1".to_string()),
                    is_active: true,
                    is_focused: false,
                },
            ],
            ..Default::default()
        };

        assert!(state.apply_event(Event::WorkspaceActivated { id: 2, focused: true }));

        assert!(!state.workspaces[0].is_active);
        assert!(!state.workspaces[0].is_focused);
        assert!(state.workspaces[1].is_active);
        assert!(state.workspaces[1].is_focused);
        assert!(state.workspaces[2].is_active);
        assert!(!state.workspaces[2].is_focused);
    }

    #[test]
    fn test_window_closed_cancels_matching_drag_only() {
        let state = Mutex::new(AppState::default());
        let drag = DragController::new();

        drag.begin_press(42, Some("eDP-1".into()), 0, true, (0.0, 0.0), (0.0, 0.0));
        let changed_other = apply_state_event_with_drag(&state, &drag, Event::WindowClosed { id: 99 });
        assert!(changed_other);
        assert_eq!(drag.active_window_id(), Some(42));
        assert!(!drag.should_cleanup_cancel());

        let changed_dragged = apply_state_event_with_drag(&state, &drag, Event::WindowClosed { id: 42 });
        assert!(changed_dragged);
        assert_eq!(drag.active_window_id(), None);
        assert!(drag.should_cleanup_cancel());
    }

    #[test]
    fn test_window_focus_changed_deactivates_previous_workspace_on_same_output() {
        let mut state = AppState {
            workspaces: vec![
                WorkspaceInfo {
                    id: 1,
                    idx: 1,
                    output: Some("eDP-1".to_string()),
                    is_active: true,
                    is_focused: true,
                },
                WorkspaceInfo {
                    id: 2,
                    idx: 2,
                    output: Some("eDP-1".to_string()),
                    is_active: false,
                    is_focused: false,
                },
                WorkspaceInfo {
                    id: 3,
                    idx: 1,
                    output: Some("DP-1".to_string()),
                    is_active: true,
                    is_focused: false,
                },
            ],
            windows: vec![
                WindowInfo {
                    id: 10,
                    title: Some("One".to_string()),
                    app_id: Some("org.example.One".to_string()),
                    pid: None,
                    workspace_id: Some(1),
                    is_focused: true,
                    layout: None,
                },
                WindowInfo {
                    id: 20,
                    title: Some("Two".to_string()),
                    app_id: Some("org.example.Two".to_string()),
                    pid: None,
                    workspace_id: Some(2),
                    is_focused: false,
                    layout: None,
                },
                WindowInfo {
                    id: 30,
                    title: Some("Three".to_string()),
                    app_id: Some("org.example.Three".to_string()),
                    pid: None,
                    workspace_id: Some(3),
                    is_focused: false,
                    layout: None,
                },
            ],
            ..Default::default()
        };

        assert!(state.apply_event(Event::WindowFocusChanged { id: Some(20) }));
        assert!(state.apply_event(Event::WindowFocusChanged { id: Some(30) }));

        assert!(!state.workspaces[0].is_active, "WS 1 on eDP-1 must be deactivated");
        assert!(state.workspaces[1].is_active, "WS 2 on eDP-1 must remain active");
        assert!(!state.workspaces[1].is_focused);
        assert!(state.workspaces[2].is_active);
        assert!(state.workspaces[2].is_focused);

        let active_map = crate::niri::viewport::active_workspace_per_output(&state.workspaces);
        assert_eq!(active_map.get("eDP-1"), Some(&2));
    }

    #[test]
    fn test_workspace_active_window_changed_does_not_trigger_reconcile() {
        let mut state = AppState::default();
        assert!(!state.apply_event(Event::WorkspaceActiveWindowChanged {
            workspace_id: 1,
            active_window_id: Some(42),
        }));
    }

    #[test]
    fn test_outputs_snapshot_ignores_empty_map() {
        let mut state = AppState::default();
        let mut non_empty = HashMap::new();
        non_empty.insert(
            "eDP-1".to_string(),
            OutputInfo {
                make: None,
                model: None,
                physical_size: None,
                logical: Some(LogicalOutput {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale: Some(1.0),
                }),
            },
        );
        assert!(state.apply_outputs_snapshot(non_empty));
        assert_eq!(state.outputs.len(), 1);

        assert!(!state.apply_outputs_snapshot(HashMap::new()));
        assert!(!state.apply_event(Event::OutputsChanged {
            outputs: Some(HashMap::new()),
        }));
        assert_eq!(state.outputs.len(), 1);
    }
}

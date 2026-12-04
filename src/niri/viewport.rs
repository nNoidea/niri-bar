use std::collections::HashMap;

use crate::niri::model::{WindowInfo, WorkspaceInfo};

/// Active workspace per output: focused > active > any. Pure for testing.
pub fn active_workspace_per_output(workspaces: &[WorkspaceInfo]) -> HashMap<String, u64> {
    let mut map: HashMap<String, u64> = HashMap::new();
    for ws in workspaces {
        if ws.is_focused {
            if let Some(ref out) = ws.output {
                map.insert(out.clone(), ws.id);
            }
        }
    }
    for ws in workspaces {
        if ws.is_active {
            if let Some(ref out) = ws.output {
                map.entry(out.clone()).or_insert(ws.id);
            }
        }
    }
    for ws in workspaces {
        if let Some(ref out) = ws.output {
            map.entry(out.clone()).or_insert(ws.id);
        }
    }
    map
}

/// Sort spatially by workspace order, then column index, then tile index. Windows without layout go last.
pub fn sort_windows_spatially(windows: &mut [WindowInfo], workspaces: &[WorkspaceInfo]) {
    let ws_order: HashMap<u64, usize> = workspaces
        .iter()
        .enumerate()
        .map(|(i, ws)| {
            let order = if ws.idx > 0 { ws.idx as usize } else { i + 1 };
            (ws.id, order)
        })
        .collect();

    windows.sort_by_key(|w| {
        let ws_idx = w
            .workspace_id
            .and_then(|id| ws_order.get(&id).copied())
            .unwrap_or(usize::MAX);
        let (col, tile) = w
            .layout
            .as_ref()
            .and_then(|l| l.pos_in_scrolling_layout)
            .unwrap_or((usize::MAX, usize::MAX));
        (ws_idx, col, tile, w.id)
    });
}

/// Filter to windows visible on `current_output`. `None` output shows
/// nothing (never leak other monitors' windows). Pure for testing.
pub fn filter_windows_for_output(
    windows: &[WindowInfo],
    workspaces: &[WorkspaceInfo],
    current_output: &Option<String>,
    only_current_workspace: bool,
) -> Vec<WindowInfo> {
    let Some(bar_out) = current_output.as_ref() else {
        return Vec::new();
    };
    let active_ws_for_bar = if only_current_workspace {
        active_workspace_per_output(workspaces).get(bar_out).copied()
    } else {
        None
    };

    let mut filtered: Vec<WindowInfo> = windows
        .iter()
        .filter(|w| {
            let Some(ws_id) = w.workspace_id else {
                return false;
            };
            let Some(ws) = workspaces.iter().find(|ws| ws.id == ws_id) else {
                return false;
            };
            if ws.output.as_deref() != Some(bar_out.as_str()) {
                return false;
            }
            if let Some(active_ws_id) = active_ws_for_bar {
                if ws.id != active_ws_id {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();
    sort_windows_spatially(&mut filtered, workspaces);
    filtered
}

/// Single Source of Truth (SSOT) for the taskbar's visible scrolling viewport.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskbarViewport {
    pub start: usize,
    pub last_focused_id: Option<u64>,
    pub total_count: usize,
    pub capacity: usize,
}

impl TaskbarViewport {
    pub fn new() -> Self {
        Self::default()
    }

    /// User-initiated scroll: moves `start` by `delta` (+1 or -1), strictly clamped to [0, max_start].
    /// Preserves manual scroll position without resetting `last_focused_id`.
    pub fn scroll_by(&mut self, delta: i32) {
        if self.total_count <= self.capacity || self.capacity == 0 {
            self.start = 0;
            return;
        }
        let max_start = self.total_count.saturating_sub(self.capacity);
        if delta > 0 {
            self.start = (self.start + delta as usize).min(max_start);
        } else if delta < 0 {
            self.start = self.start.saturating_sub((-delta) as usize);
        }
    }

    /// Update viewport during reconcile.
    /// - Clamps `start` if window count or capacity shrank.
    /// - Only shifts `start` based on `focused_idx` if `focused_id` changed (user selected another window).
    pub fn update(
        &mut self,
        focused_id: Option<u64>,
        focused_idx: Option<usize>,
        total_count: usize,
        capacity: usize,
        safety_margin: usize,
    ) {
        self.total_count = total_count;
        self.capacity = capacity;

        if total_count <= capacity || capacity == 0 {
            self.start = 0;
            self.last_focused_id = focused_id;
            return;
        }

        let max_start = total_count.saturating_sub(capacity);
        self.start = self.start.min(max_start);

        let focus_changed = focused_id != self.last_focused_id;
        self.last_focused_id = focused_id;

        if focus_changed {
            if let Some(f_idx) = focused_idx {
                if f_idx < total_count {
                    let safe_margin = safety_margin.min((capacity.saturating_sub(1)) / 2);
                    let upper_threshold = self.start + capacity - 1 - safe_margin;
                    let lower_threshold = self.start + safe_margin;

                    if f_idx > upper_threshold {
                        let shift = f_idx - upper_threshold;
                        self.start = (self.start + shift).min(max_start);
                    } else if f_idx < lower_threshold {
                        let shift = lower_threshold - f_idx;
                        self.start = self.start.saturating_sub(shift);
                    }
                }
            }
        }
    }

    /// Calculate visible window slice `[start, end)`.
    /// When `total_count > capacity`, renders `capacity + 1` icons so the cut-off
    /// half icon is visible peeking into the modules area, preserving CSS padding.
    pub fn visible_range(&self) -> (usize, usize) {
        if self.total_count == 0 || self.capacity == 0 {
            return (0, 0);
        }
        if self.total_count <= self.capacity {
            return (0, self.total_count);
        }
        let end = (self.start + self.capacity + 1).min(self.total_count);
        (self.start, end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::niri::model::WindowLayout;

    fn viewport_step(
        start: usize,
        total_count: usize,
        capacity: usize,
        safety_margin: usize,
        focused_idx: Option<usize>,
    ) -> (usize, usize) {
        let mut vp = TaskbarViewport {
            start,
            last_focused_id: None,
            total_count,
            capacity,
        };
        vp.update(Some(1), focused_idx, total_count, capacity, safety_margin);
        vp.visible_range()
    }

    #[test]
    fn test_taskbar_spatial_sorting() {
        let mut windows = [
            WindowInfo {
                id: 1,
                title: Some("Col 2 Tile 0".to_string()),
                workspace_id: Some(1),
                layout: Some(WindowLayout {
                    pos_in_scrolling_layout: Some((2, 0)),
                }),
                ..Default::default()
            },
            WindowInfo {
                id: 2,
                title: Some("Col 0 Tile 1".to_string()),
                workspace_id: Some(1),
                layout: Some(WindowLayout {
                    pos_in_scrolling_layout: Some((0, 1)),
                }),
                ..Default::default()
            },
            WindowInfo {
                id: 3,
                title: Some("Col 0 Tile 0".to_string()),
                workspace_id: Some(1),
                layout: Some(WindowLayout {
                    pos_in_scrolling_layout: Some((0, 0)),
                }),
                ..Default::default()
            },
            WindowInfo {
                id: 4,
                title: Some("Col 1 Tile 0".to_string()),
                workspace_id: Some(1),
                layout: Some(WindowLayout {
                    pos_in_scrolling_layout: Some((1, 0)),
                }),
                ..Default::default()
            },
        ];

        sort_windows_spatially(&mut windows, &[]);

        assert_eq!(windows[0].id, 3);
        assert_eq!(windows[1].id, 2);
        assert_eq!(windows[2].id, 4);
        assert_eq!(windows[3].id, 1);
    }

    #[test]
    fn test_taskbar_workspace_filtering() {
        let workspaces = [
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
        ];

        let windows = [
            WindowInfo {
                id: 10,
                workspace_id: Some(1),
                is_focused: true,
                ..Default::default()
            },
            WindowInfo {
                id: 20,
                workspace_id: Some(2),
                ..Default::default()
            },
            WindowInfo {
                id: 30,
                workspace_id: Some(3),
                ..Default::default()
            },
        ];

        let current_output = Some("eDP-1".to_string());

        let only_current = filter_windows_for_output(&windows, &workspaces, &current_output, true);
        assert_eq!(only_current.len(), 1);
        assert_eq!(only_current[0].id, 10);

        let all_on_output = filter_windows_for_output(&windows, &workspaces, &current_output, false);
        assert_eq!(all_on_output.len(), 2);
        assert_eq!(all_on_output[0].id, 10);
        assert_eq!(all_on_output[1].id, 20);
    }

    #[test]
    fn test_taskbar_groups_by_workspace_then_spatial_order() {
        let workspaces = [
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
        ];

        let windows = [
            WindowInfo {
                id: 10,
                workspace_id: Some(2),
                layout: Some(WindowLayout {
                    pos_in_scrolling_layout: Some((0, 0)),
                }),
                ..Default::default()
            },
            WindowInfo {
                id: 20,
                workspace_id: Some(1),
                layout: Some(WindowLayout {
                    pos_in_scrolling_layout: Some((1, 0)),
                }),
                ..Default::default()
            },
            WindowInfo {
                id: 30,
                workspace_id: Some(1),
                is_focused: true,
                layout: Some(WindowLayout {
                    pos_in_scrolling_layout: Some((0, 0)),
                }),
                ..Default::default()
            },
            WindowInfo {
                id: 40,
                workspace_id: Some(2),
                layout: Some(WindowLayout {
                    pos_in_scrolling_layout: Some((1, 0)),
                }),
                ..Default::default()
            },
        ];

        let current_output = Some("eDP-1".to_string());
        let result = filter_windows_for_output(&windows, &workspaces, &current_output, false);

        let ids: Vec<u64> = result.iter().map(|w| w.id).collect();
        assert_eq!(ids, vec![30, 20, 10, 40]);
    }

    #[test]
    fn test_taskbar_unresolved_output_shows_nothing() {
        let workspaces = [WorkspaceInfo {
            id: 1,
            idx: 1,
            output: Some("eDP-1".to_string()),
            is_active: true,
            is_focused: true,
        }];
        let windows = [WindowInfo {
            id: 10,
            workspace_id: Some(1),
            is_focused: true,
            ..Default::default()
        }];
        let filtered = filter_windows_for_output(&windows, &workspaces, &None, false);
        assert!(filtered.is_empty());
    }

    #[test]
    fn test_taskbar_viewport_empty_or_zero_capacity() {
        assert_eq!(viewport_step(0, 0, 5, 1, None), (0, 0));
        assert_eq!(viewport_step(0, 10, 0, 1, None), (0, 0));
    }

    #[test]
    fn test_taskbar_viewport_fits_within_capacity() {
        assert_eq!(viewport_step(0, 4, 5, 1, Some(2)), (0, 4));
        assert_eq!(viewport_step(0, 5, 5, 1, Some(4)), (0, 5));
    }

    #[test]
    fn test_taskbar_viewport_forward_navigation_without_safety() {
        assert_eq!(viewport_step(0, 10, 5, 0, Some(0)), (0, 6));
        assert_eq!(viewport_step(0, 10, 5, 0, Some(4)), (0, 6));
        assert_eq!(viewport_step(0, 10, 5, 0, Some(5)), (1, 7));
        assert_eq!(viewport_step(1, 10, 5, 0, Some(6)), (2, 8));
    }

    #[test]
    fn test_taskbar_viewport_forward_navigation_with_safety() {
        assert_eq!(viewport_step(0, 10, 5, 1, Some(3)), (0, 6));
        assert_eq!(viewport_step(0, 10, 5, 1, Some(4)), (1, 7));
        assert_eq!(viewport_step(1, 10, 5, 1, Some(5)), (2, 8));
    }

    #[test]
    fn test_taskbar_viewport_backward_hysteresis_and_threshold() {
        assert_eq!(viewport_step(4, 10, 5, 1, Some(7)), (4, 10));
        assert_eq!(viewport_step(4, 10, 5, 1, Some(6)), (4, 10));
        assert_eq!(viewport_step(4, 10, 5, 1, Some(5)), (4, 10));
        assert_eq!(viewport_step(4, 10, 5, 1, Some(4)), (3, 9));
        assert_eq!(viewport_step(3, 10, 5, 1, Some(0)), (0, 6));
    }

    #[test]
    fn test_taskbar_viewport_large_jump() {
        let (start, end) = viewport_step(0, 100, 10, 1, Some(89));
        assert_eq!((start, end), (81, 92));
        assert!(89 >= start && 89 < end);

        let (start, end) = viewport_step(0, 100, 10, 1, Some(99));
        assert_eq!((start, end), (90, 100));
    }

    #[test]
    fn test_taskbar_viewport_no_focus_keeps_valid_range() {
        assert_eq!(viewport_step(2, 10, 5, 1, None), (2, 8));
        assert_eq!(viewport_step(8, 10, 5, 1, None), (5, 10));
    }

    #[test]
    fn test_taskbar_viewport_manual_scroll_retention() {
        let mut vp = TaskbarViewport::new();
        vp.update(Some(101), Some(0), 10, 5, 1);
        assert_eq!(vp.start, 0);

        vp.scroll_by(2);
        assert_eq!(vp.start, 2);

        vp.update(Some(101), Some(0), 10, 5, 1);
        assert_eq!(vp.start, 2);

        vp.scroll_by(10);
        assert_eq!(vp.start, 5);

        vp.scroll_by(-2);
        assert_eq!(vp.start, 3);
    }

    #[test]
    fn test_taskbar_viewport_focus_change_triggers_auto_scroll() {
        let mut vp = TaskbarViewport::new();
        vp.update(Some(101), Some(0), 10, 5, 1);
        assert_eq!(vp.start, 0);

        vp.update(Some(105), Some(4), 10, 5, 1);
        assert_eq!(vp.start, 1);

        vp.update(Some(109), Some(8), 10, 5, 1);
        assert_eq!(vp.start, 5);
    }

    #[test]
    fn test_taskbar_viewport_clamping_on_window_shrink() {
        let mut vp = TaskbarViewport::new();
        vp.start = 5;
        vp.update(Some(101), Some(0), 4, 5, 1);
        assert_eq!(vp.start, 0);
    }

    #[test]
    fn test_taskbar_viewport_visible_range() {
        let mut vp = TaskbarViewport::new();
        vp.update(None, None, 0, 5, 1);
        assert_eq!(vp.visible_range(), (0, 0));

        vp.update(None, None, 4, 5, 1);
        assert_eq!(vp.visible_range(), (0, 4));

        vp.update(None, None, 5, 5, 1);
        assert_eq!(vp.visible_range(), (0, 5));

        vp.update(None, None, 10, 5, 1);
        vp.start = 2;
        assert_eq!(vp.visible_range(), (2, 8));

        vp.start = 5;
        assert_eq!(vp.visible_range(), (5, 10));
    }
}

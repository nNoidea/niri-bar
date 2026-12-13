use std::collections::HashMap;
use std::sync::Mutex;

use crate::niri::model::{LogicalOutput, OutputInfo, WindowInfo, WorkspaceInfo};
use crate::niri::state::AppState;
use crate::niri::viewport::{active_workspace_per_output, filter_windows_for_output};

#[derive(Clone, Debug)]
pub struct GlobalDragState {
    pub window_id: u64,
    pub source_output: Option<String>,
    pub source_index: usize,
    pub start_root_x: f64,
    pub start_root_y: f64,
    pub current_global_x: f64,
    pub current_global_y: f64,
    pub is_dragging: bool,
    /// Local (same-output) reorder slot, updated live while hovering the
    /// source bar. `target_slot` is the cross-monitor preview slot applied
    /// to the *remote* bar. Two fields are intentional: local motion updates
    /// `current_target_slot` every pointer event, while cross-monitor hover
    /// only updates `target_slot` when the preview slot is computed in
    /// `reconcile`. `decide_drag_action` prefers the cross-monitor target.
    pub current_target_slot: usize,
    pub target_output: Option<String>,
    pub target_slot: usize,
    /// True once the remote `reconcile` has computed `target_slot` for the
    /// current `target_output`. Guards fast-drop: releasing before the next
    /// updater wakeup must not use a stale slot (falls back to append).
    pub target_slot_valid: bool,
    /// Snapshot of `TaskbarConfig::only_current_workspace` when the drag began,
    /// so drop slot indices match the filtered window list shown on the bar.
    pub only_current_workspace: bool,
}

/// Drag-start threshold in GTK4 logical coordinates.
pub const DRAG_THRESHOLD_LOGICAL_PX: f64 = 6.0;

/// Snapshot returned when a motion event exceeds the drag threshold.
pub struct DragMotionStep {
    pub just_started: bool,
    pub source_output: Option<String>,
    pub prev_target: Option<String>,
}

#[derive(Default)]
struct DragInner {
    active: Option<GlobalDragState>,
    cancelled: Option<u64>,
}

/// Owned cross-thread coordinator for taskbar drag state and background
/// cancellation handoffs (pure Rust state; GTK overlays live in `drag::overlay`).
pub struct DragController {
    inner: Mutex<DragInner>,
}

impl Default for DragController {
    fn default() -> Self {
        Self::new()
    }
}

impl DragController {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(DragInner::default()),
        }
    }

    pub fn snapshot(&self) -> Option<GlobalDragState> {
        crate::util::lock(&self.inner).active.clone()
    }

    #[cfg(test)]
    pub(crate) fn active_window_id(&self) -> Option<u64> {
        crate::util::lock(&self.inner).active.as_ref().map(|d| d.window_id)
    }

    pub fn begin_press(
        &self,
        window_id: u64,
        source_output: Option<String>,
        source_index: usize,
        only_current_workspace: bool,
        start_root: (f64, f64),
        start_global: (f64, f64),
    ) {
        let mut inner = crate::util::lock(&self.inner);
        // Single-drag guard: never clobber an active drag from another button/overlay.
        if inner
            .active
            .as_ref()
            .is_some_and(|e| e.is_dragging && e.window_id != window_id)
        {
            return;
        }
        inner.active = Some(GlobalDragState {
            window_id,
            source_output,
            source_index,
            start_root_x: start_root.0,
            start_root_y: start_root.1,
            current_global_x: start_global.0,
            current_global_y: start_global.1,
            is_dragging: false,
            current_target_slot: source_index,
            target_output: None,
            target_slot: source_index,
            target_slot_valid: false,
            only_current_workspace,
        });
    }

    pub fn check_motion_step(&self, window_id: u64, root_x: f64, root_y: f64) -> Option<DragMotionStep> {
        let mut inner = crate::util::lock(&self.inner);
        let drag = inner.active.as_mut()?;
        if drag.window_id != window_id {
            return None;
        }
        let (dx, dy) = (root_x - drag.start_root_x, root_y - drag.start_root_y);
        if (dx * dx + dy * dy).sqrt() <= DRAG_THRESHOLD_LOGICAL_PX {
            return None;
        }
        let just_started = !drag.is_dragging;
        if just_started {
            drag.is_dragging = true;
        }
        Some(DragMotionStep {
            just_started,
            source_output: drag.source_output.clone(),
            prev_target: drag.target_output.clone(),
        })
    }

    pub fn overlay_drag_source(&self, window_id: u64) -> Option<Option<String>> {
        let inner = crate::util::lock(&self.inner);
        match inner.active.as_ref() {
            Some(d) if d.window_id == window_id => Some(d.source_output.clone()),
            _ => None,
        }
    }

    /// Store a new pointer position + cross-monitor target for `window_id`.
    /// Invalidates the preview slot until the remote `reconcile` recomputes it.
    pub fn store_position(&self, window_id: u64, global_x: f64, global_y: f64, target: Option<String>) {
        let mut inner = crate::util::lock(&self.inner);
        if let Some(ref mut d) = inner.active {
            if d.window_id == window_id {
                if d.target_output != target {
                    d.target_slot_valid = false;
                }
                d.current_global_x = global_x;
                d.current_global_y = global_y;
                d.target_output = target;
            }
        }
    }

    pub fn set_current_slot(&self, window_id: u64, slot: usize) {
        let mut inner = crate::util::lock(&self.inner);
        if let Some(ref mut d) = inner.active {
            if d.window_id == window_id {
                d.current_target_slot = slot;
                d.target_slot = slot;
            }
        }
    }

    pub fn set_cross_monitor_preview_slot(&self, window_id: u64, slot: usize) {
        let mut inner = crate::util::lock(&self.inner);
        if let Some(ref mut d) = inner.active {
            if d.window_id == window_id {
                d.target_slot = slot;
                d.target_slot_valid = true;
            }
        }
    }

    /// Background-safe cancellation when Niri closes `window_id`.
    pub fn cancel_window(&self, window_id: u64) -> bool {
        let mut inner = crate::util::lock(&self.inner);
        if inner.active.as_ref().is_some_and(|d| d.window_id == window_id) {
            inner.active.take();
            inner.cancelled = Some(window_id);
            true
        } else {
            false
        }
    }

    /// Main-thread check: consumes any pending background cancel and reports whether
    /// GTK cursor/overlay cleanup should run now (never clobbering a newer drag).
    pub fn should_cleanup_cancel(&self) -> bool {
        let mut inner = crate::util::lock(&self.inner);
        let Some(cancelled_id) = inner.cancelled.take() else {
            return false;
        };
        let current_id = inner.active.as_ref().map(|d| d.window_id);
        current_id.is_none() || current_id == Some(cancelled_id)
    }

    /// Escape-key cancellation: clears active drag only if it belongs to `window_id`.
    pub fn cancel_if_matching(&self, window_id: u64) -> bool {
        let mut inner = crate::util::lock(&self.inner);
        if inner.active.as_ref().is_some_and(|d| d.window_id == window_id) {
            inner.active.take();
            true
        } else {
            false
        }
    }

    /// Unconditionally clears any active drag (e.g. on monitor disconnect or config hot-reload).
    pub fn cancel_active(&self) -> bool {
        crate::util::lock(&self.inner).active.take().is_some()
    }

    /// True if `window_id` is currently the active, threshold-crossed drag.
    pub(crate) fn is_actively_dragging(&self, window_id: u64) -> bool {
        crate::util::lock(&self.inner)
            .active
            .as_ref()
            .is_some_and(|d| d.window_id == window_id && d.is_dragging)
    }

    /// Take the active drag (if it belongs to `window_id`), decide the action,
    /// and dispatch the Niri IPC off the GTK thread. Returns `true` if a
    /// matching drag was taken.
    pub fn finish_drag(&self, window_id: u64, state: &Mutex<AppState>, click_to_focus: bool) -> bool {
        // Fixed lock order: release DragController's mutex before locking AppState.
        let drag_opt = {
            let mut inner = crate::util::lock(&self.inner);
            match inner.active.take() {
                Some(d) if d.window_id == window_id => Some(d),
                other => {
                    inner.active = other;
                    None
                }
            }
        };

        let action = match drag_opt {
            Some(ref d) => {
                log_debug!("drag", "Finishing drag win={}", d.window_id);
                let action = {
                    let st = crate::util::lock(state);
                    decide_drag_action(d, &st.windows, &st.workspaces, click_to_focus)
                };
                if d.is_dragging && action == DragAction::None {
                    log_debug!(
                        "drag",
                        "Dropping active drag win={} with no action (target_output={:?}, slot {}/{})",
                        d.window_id,
                        d.target_output,
                        d.current_target_slot,
                        d.source_index
                    );
                }
                action
            }
            None => return false,
        };

        dispatch_drag_action(window_id, action);
        true
    }

    #[cfg(test)]
    pub(crate) fn set_for_test(&self, drag: Option<GlobalDragState>) {
        crate::util::lock(&self.inner).active = drag;
    }

    #[cfg(test)]
    pub(crate) fn is_dragging_or_activate_test(&self, window_id: u64, activate: bool) -> bool {
        let mut inner = crate::util::lock(&self.inner);
        if let Some(ref mut d) = inner.active {
            if d.window_id == window_id {
                if activate {
                    d.is_dragging = true;
                }
                return d.is_dragging;
            }
        }
        false
    }
}

/// IPC action decided at drag release. Pure decision (no I/O) so it is unit-testable;
/// `DragController::finish_drag` dispatches it asynchronously on the shared Tokio runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DragAction {
    None,
    MoveToMonitor {
        output: String,
        /// Target workspace ID on `output` when dropping onto a non-active workspace.
        workspace_id: Option<u64>,
        /// 1-based column slot within the target workspace, or `None` to append
        /// when the preview slot was never computed (fast flick-and-release).
        slot_1based: Option<usize>,
    },
    MoveToWorkspace {
        workspace_id: u64,
        col_1based: usize,
    },
    MoveToColumn {
        col_1based: usize,
    },
    Focus,
}

/// Count distinct scrolling columns in `windows` belonging to `workspace_id`,
/// optionally excluding `exclude_col` (the dragged window's own column when
/// reordering within the same workspace). Windows without a scrolling layout
/// position count as one column each so tests and fallback layouts behave sanely.
fn count_columns_in_workspace(windows: &[&WindowInfo], workspace_id: u64, exclude_col: Option<usize>) -> usize {
    let mut seen_cols: Vec<usize> = Vec::new();
    let mut unpositioned = 0usize;
    for w in windows {
        if w.workspace_id != Some(workspace_id) {
            continue;
        }
        match w.layout.as_ref().and_then(|l| l.pos_in_scrolling_layout) {
            Some((col, _)) => {
                if exclude_col == Some(col) {
                    continue;
                }
                if !seen_cols.contains(&col) {
                    seen_cols.push(col);
                }
            }
            None => unpositioned += 1,
        }
    }
    seen_cols.len() + unpositioned
}

fn resolve_cross_monitor_drop(
    drag: &GlobalDragState,
    target_out: &str,
    windows: &[WindowInfo],
    workspaces: &[WorkspaceInfo],
) -> DragAction {
    if !drag.target_slot_valid {
        return DragAction::MoveToMonitor {
            output: target_out.to_string(),
            workspace_id: None,
            slot_1based: None,
        };
    }

    let target_filtered: Vec<WindowInfo> = filter_windows_for_output(
        windows,
        workspaces,
        &Some(target_out.to_string()),
        drag.only_current_workspace,
    )
    .into_iter()
    .filter(|w| w.id != drag.window_id)
    .collect();

    if target_filtered.is_empty() {
        return DragAction::MoveToMonitor {
            output: target_out.to_string(),
            workspace_id: None,
            slot_1based: Some(drag.target_slot + 1),
        };
    }

    let slot = drag.target_slot.min(target_filtered.len());
    let anchor = if slot < target_filtered.len() {
        &target_filtered[slot]
    } else {
        &target_filtered[slot - 1]
    };

    let Some(target_ws) = anchor.workspace_id else {
        return DragAction::MoveToMonitor {
            output: target_out.to_string(),
            workspace_id: None,
            slot_1based: Some(drag.target_slot + 1),
        };
    };

    let prefix: Vec<&WindowInfo> = target_filtered[..slot].iter().collect();
    let col_1based = count_columns_in_workspace(&prefix, target_ws, None) + 1;
    let active_ws = active_workspace_per_output(workspaces).get(target_out).copied();
    let workspace_id = if active_ws == Some(target_ws) {
        None
    } else {
        Some(target_ws)
    };

    DragAction::MoveToMonitor {
        output: target_out.to_string(),
        workspace_id,
        slot_1based: Some(col_1based),
    }
}

fn resolve_same_monitor_drop(
    drag: &GlobalDragState,
    windows: &[WindowInfo],
    workspaces: &[WorkspaceInfo],
) -> DragAction {
    if drag.current_target_slot == drag.source_index {
        return DragAction::None;
    }

    let filtered = filter_windows_for_output(windows, workspaces, &drag.source_output, drag.only_current_workspace);
    let Some(dragged_win) = filtered.iter().find(|w| w.id == drag.window_id) else {
        return if windows.is_empty() {
            DragAction::MoveToColumn {
                col_1based: drag.current_target_slot + 1,
            }
        } else {
            DragAction::None
        };
    };

    let others: Vec<&WindowInfo> = filtered.iter().filter(|w| w.id != drag.window_id).collect();
    if others.is_empty() {
        return DragAction::None;
    }

    let slot = drag.current_target_slot.min(others.len());
    // When dragging earlier (slot < source_index), the pointer hovered the item now at
    // `others[slot]` (placed before it). When dragging later (slot > source_index), the
    // pointer hovered the item now at `others[slot - 1]` (placed after it).
    let anchor = if slot < drag.source_index {
        others.get(slot).or_else(|| others.last())
    } else {
        others.get(slot.saturating_sub(1)).or_else(|| others.first())
    };

    let source_ws = dragged_win.workspace_id;
    let target_ws = anchor.and_then(|w| w.workspace_id);
    let source_col = dragged_win
        .layout
        .as_ref()
        .and_then(|l| l.pos_in_scrolling_layout)
        .map(|(c, _)| c);

    match (source_ws, target_ws) {
        (Some(src_ws), Some(dst_ws)) => {
            let exclude_col = if src_ws == dst_ws { source_col } else { None };
            let col_1based = count_columns_in_workspace(&others[..slot], dst_ws, exclude_col) + 1;
            if src_ws == dst_ws {
                DragAction::MoveToColumn { col_1based }
            } else {
                DragAction::MoveToWorkspace {
                    workspace_id: dst_ws,
                    col_1based,
                }
            }
        }
        _ => DragAction::MoveToColumn { col_1based: slot + 1 },
    }
}

/// Decide the release action for a taken drag state.
///
/// Niri column indices are 1-based per workspace; internal taskbar slots are
/// 0-based across all windows rendered on the bar.
pub fn decide_drag_action(
    drag: &GlobalDragState,
    windows: &[WindowInfo],
    workspaces: &[WorkspaceInfo],
    click_to_focus: bool,
) -> DragAction {
    if !drag.is_dragging {
        return if click_to_focus {
            DragAction::Focus
        } else {
            DragAction::None
        };
    }
    if let Some(ref target_out) = drag.target_output {
        return resolve_cross_monitor_drop(drag, target_out, windows, workspaces);
    }
    resolve_same_monitor_drop(drag, windows, workspaces)
}

fn dispatch_drag_action(window_id: u64, action: DragAction) {
    match action {
        DragAction::None => {}
        DragAction::MoveToMonitor {
            output,
            workspace_id,
            slot_1based,
        } => {
            crate::runtime::spawn(async move {
                if let Err(e) =
                    crate::niri::ipc::move_window_to_monitor(window_id, &output, workspace_id, slot_1based).await
                {
                    log_warn!(
                        "drag",
                        "Move window {window_id} to {output} (ws={workspace_id:?}, slot={slot_1based:?}) failed: {e}"
                    );
                }
            });
        }
        DragAction::MoveToWorkspace {
            workspace_id,
            col_1based,
        } => {
            crate::runtime::spawn(async move {
                if let Err(e) = crate::niri::ipc::move_window_to_workspace(window_id, workspace_id, col_1based).await {
                    log_warn!(
                        "drag",
                        "Move window {window_id} to workspace {workspace_id} column {col_1based} failed: {e}"
                    );
                }
            });
        }
        DragAction::MoveToColumn { col_1based } => {
            crate::runtime::spawn(async move {
                if let Err(e) = crate::niri::ipc::move_window_to_column(window_id, col_1based).await {
                    log_warn!("drag", "Move window {window_id} to column {col_1based} failed: {e}");
                }
            });
        }
        DragAction::Focus => {
            crate::runtime::spawn(async move {
                if let Err(e) = crate::niri::ipc::focus_window(window_id).await {
                    log_warn!("drag", "Focus window {window_id} failed: {e}");
                }
            });
        }
    }
}

/// Hover decision from an already-resolved hover output. Pure.
pub fn decide_hover_target(hover_output: Option<String>, source_output: &Option<String>) -> (bool, Option<String>) {
    let is_cross = hover_output.is_some() && hover_output != *source_output;
    let target = if is_cross { hover_output } else { None };
    (is_cross, target)
}

pub fn logical_bar_origin(logical: &LogicalOutput, position: crate::config::BarPosition, bar_size: i32) -> (f64, f64) {
    let (off_x, off_y) = match position {
        crate::config::BarPosition::Left | crate::config::BarPosition::Top => (0, 0),
        crate::config::BarPosition::Right => (logical.width.saturating_sub(bar_size.max(0) as u32) as i32, 0),
        crate::config::BarPosition::Bottom => (0, logical.height.saturating_sub(bar_size.max(0) as u32) as i32),
    };
    (f64::from(logical.x + off_x), f64::from(logical.y + off_y))
}

/// Compute the top-left logical coordinates of a bar on its output in Niri space.
pub fn bar_logical_origin(
    output_name: &str,
    outputs: &HashMap<String, OutputInfo>,
    position: crate::config::BarPosition,
    bar_size: i32,
) -> (f64, f64) {
    outputs
        .get(output_name)
        .and_then(|out| out.logical.as_ref())
        .map_or((0.0, 0.0), |l| logical_bar_origin(l, position, bar_size))
}

/// Find which Niri output contains the given point in Niri logical space.
pub fn find_output_at_point(px: f64, py: f64, outputs: &HashMap<String, OutputInfo>) -> Option<String> {
    let mut sorted: Vec<(&String, &OutputInfo)> = outputs.iter().collect();
    sorted.sort_by_key(|(name, _)| name.as_str());

    let mut best: Option<(&String, f64)> = None;
    for (name, out) in sorted {
        let Some(ref logical) = out.logical else {
            continue;
        };
        let min_x = f64::from(logical.x);
        let max_x = f64::from(logical.x + logical.width as i32);
        let min_y = f64::from(logical.y);
        let max_y = f64::from(logical.y + logical.height as i32);

        if px >= min_x && px < max_x && py >= min_y && py < max_y {
            return Some(name.clone());
        }

        let dx = px - px.clamp(min_x, max_x);
        let dy = py - py.clamp(min_y, max_y);
        let dist_sq = dx * dx + dy * dy;
        if best.is_none_or(|(_, b)| dist_sq < b) {
            best = Some((name, dist_sq));
        }
    }
    best.map(|(name, _)| name.clone())
}

/// Map a GDK root point (surface-local to the bar window on `source_output`) into
/// Niri logical space and resolve the hovered output.
pub fn map_root_to_niri(
    root_x: f64,
    root_y: f64,
    source_output: &Option<String>,
    outputs: &HashMap<String, OutputInfo>,
    position: crate::config::BarPosition,
    bar_size: i32,
) -> ((f64, f64), Option<String>) {
    let (bar_x, bar_y) = source_output
        .as_deref()
        .map(|o| bar_logical_origin(o, outputs, position, bar_size))
        .unwrap_or((0.0, 0.0));
    let global_x = bar_x + root_x;
    let global_y = bar_y + root_y;
    let hover = find_output_at_point(global_x, global_y, outputs);
    ((global_x, global_y), hover)
}

/// One child's extent along the drag axis (x/width or y/height).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildBounds {
    pub pos: i32,
    pub len: i32,
}

/// Decide the same-monitor reorder slot from the pointer position along the drag axis.
pub fn reorder_target(bounds: &[ChildBounds], pointer: i32, current_pos: usize) -> usize {
    let total = bounds.len();
    if total <= 1 {
        return current_pos.min(total.saturating_sub(1));
    }
    for (idx, b) in bounds.iter().enumerate() {
        if pointer >= b.pos && pointer < b.pos + b.len {
            return idx;
        }
    }
    let first = &bounds[0];
    let last = &bounds[total - 1];
    if pointer < first.pos {
        0
    } else if pointer >= last.pos + last.len {
        total - 1
    } else {
        current_pos
    }
}

#[cfg(test)]
pub(crate) fn test_drag_fixture() -> GlobalDragState {
    GlobalDragState {
        window_id: 7,
        source_output: Some("eDP-1".into()),
        source_index: 1,
        start_root_x: 0.0,
        start_root_y: 0.0,
        current_global_x: 0.0,
        current_global_y: 0.0,
        is_dragging: true,
        current_target_slot: 1,
        target_output: None,
        target_slot: 1,
        target_slot_valid: false,
        only_current_workspace: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BarPosition;

    #[test]
    fn test_decide_drag_action() {
        let click = GlobalDragState {
            is_dragging: false,
            ..test_drag_fixture()
        };
        assert_eq!(decide_drag_action(&click, &[], &[], true), DragAction::Focus);
        assert_eq!(decide_drag_action(&click, &[], &[], false), DragAction::None);

        let mut cross = test_drag_fixture();
        cross.target_output = Some("DP-1".into());
        cross.target_slot = 2;
        cross.target_slot_valid = true;
        assert_eq!(
            decide_drag_action(&cross, &[], &[], true),
            DragAction::MoveToMonitor {
                output: "DP-1".into(),
                workspace_id: None,
                slot_1based: Some(3),
            }
        );

        let mut fast = test_drag_fixture();
        fast.target_output = Some("DP-1".into());
        fast.target_slot = 0;
        fast.target_slot_valid = false;
        assert_eq!(
            decide_drag_action(&fast, &[], &[], true),
            DragAction::MoveToMonitor {
                output: "DP-1".into(),
                workspace_id: None,
                slot_1based: None,
            }
        );

        let mut local = test_drag_fixture();
        local.current_target_slot = 0;
        assert_eq!(
            decide_drag_action(&local, &[], &[], true),
            DragAction::MoveToColumn { col_1based: 1 }
        );

        assert_eq!(
            decide_drag_action(&test_drag_fixture(), &[], &[], true),
            DragAction::None
        );
    }

    #[test]
    fn test_decide_drag_action_multi_workspace_same_monitor() {
        use crate::niri::model::{WindowInfo, WindowLayout, WorkspaceInfo};

        let workspaces = vec![
            WorkspaceInfo {
                id: 10,
                idx: 1,
                output: Some("eDP-1".into()),
                is_active: false,
                is_focused: false,
            },
            WorkspaceInfo {
                id: 20,
                idx: 2,
                output: Some("eDP-1".into()),
                is_active: true,
                is_focused: true,
            },
        ];
        let win = |id: u64, ws: u64, col: usize, tile: usize| WindowInfo {
            id,
            workspace_id: Some(ws),
            layout: Some(WindowLayout {
                pos_in_scrolling_layout: Some((col, tile)),
            }),
            ..Default::default()
        };
        // Bar order: [1(ws10,c1), 2(ws20,c1), 3(ws20,c2), 4(ws20,c3)]
        let windows = vec![win(1, 10, 1, 1), win(2, 20, 1, 1), win(3, 20, 2, 1), win(4, 20, 3, 1)];

        let make_drag = |window_id: u64, source_index: usize, target_slot: usize| GlobalDragState {
            window_id,
            source_output: Some("eDP-1".into()),
            source_index,
            current_target_slot: target_slot,
            only_current_workspace: false,
            ..test_drag_fixture()
        };

        // Drag win 4 (idx 3) before win 3 (slot 2) -> col 2 in ws20
        assert_eq!(
            decide_drag_action(&make_drag(4, 3, 2), &windows, &workspaces, true),
            DragAction::MoveToColumn { col_1based: 2 }
        );
        // Drag win 4 (idx 3) before win 2 (slot 1) -> col 1 in ws20
        assert_eq!(
            decide_drag_action(&make_drag(4, 3, 1), &windows, &workspaces, true),
            DragAction::MoveToColumn { col_1based: 1 }
        );
        // Drag win 4 (idx 3) before win 1 (slot 0, ws10) -> move to ws10 col 1
        assert_eq!(
            decide_drag_action(&make_drag(4, 3, 0), &windows, &workspaces, true),
            DragAction::MoveToWorkspace {
                workspace_id: 10,
                col_1based: 1,
            }
        );

        // Bar order after moving win 4 to col 1 of ws20: [1(ws10), 4(ws20,c1), 2(ws20,c2), 3(ws20,c3)]
        let windows_after = vec![win(1, 10, 1, 1), win(4, 20, 1, 1), win(2, 20, 2, 1), win(3, 20, 3, 1)];
        // Drag win 4 (idx 1) after win 2 (slot 2) -> col 2 in ws20
        assert_eq!(
            decide_drag_action(&make_drag(4, 1, 2), &windows_after, &workspaces, true),
            DragAction::MoveToColumn { col_1based: 2 }
        );
        // Drag win 4 (idx 1) after win 3 (slot 3) -> col 3 in ws20
        assert_eq!(
            decide_drag_action(&make_drag(4, 1, 3), &windows_after, &workspaces, true),
            DragAction::MoveToColumn { col_1based: 3 }
        );

        // Drag win 1 (idx 0, ws10) after win 2 (slot 1, ws20) -> move to ws20 col 2
        assert_eq!(
            decide_drag_action(&make_drag(1, 0, 1), &windows, &workspaces, true),
            DragAction::MoveToWorkspace {
                workspace_id: 20,
                col_1based: 2,
            }
        );
    }

    #[test]
    fn test_decide_drag_action_stacked_columns_counts_distinct_columns() {
        use crate::niri::model::{WindowInfo, WindowLayout, WorkspaceInfo};

        let workspaces = vec![WorkspaceInfo {
            id: 10,
            idx: 1,
            output: Some("eDP-1".into()),
            is_active: true,
            is_focused: true,
        }];
        let win = |id: u64, col: usize, tile: usize| WindowInfo {
            id,
            workspace_id: Some(10),
            layout: Some(WindowLayout {
                pos_in_scrolling_layout: Some((col, tile)),
            }),
            ..Default::default()
        };
        // Col 1 has 2 stacked windows (1, 2); Col 2 has (3); Col 3 has (4).
        let windows = vec![win(1, 1, 1), win(2, 1, 2), win(3, 2, 1), win(4, 3, 1)];
        let drag = GlobalDragState {
            window_id: 4,
            source_output: Some("eDP-1".into()),
            source_index: 3,
            current_target_slot: 2,
            only_current_workspace: true,
            ..test_drag_fixture()
        };
        assert_eq!(
            decide_drag_action(&drag, &windows, &workspaces, true),
            DragAction::MoveToColumn { col_1based: 2 }
        );
    }

    #[test]
    fn test_decide_drag_action_cross_monitor_multi_workspace() {
        use crate::niri::model::{WindowInfo, WindowLayout, WorkspaceInfo};

        let workspaces = vec![
            WorkspaceInfo {
                id: 10,
                idx: 1,
                output: Some("eDP-1".into()),
                is_active: true,
                is_focused: true,
            },
            WorkspaceInfo {
                id: 30,
                idx: 1,
                output: Some("DP-1".into()),
                is_active: false,
                is_focused: false,
            },
            WorkspaceInfo {
                id: 40,
                idx: 2,
                output: Some("DP-1".into()),
                is_active: true,
                is_focused: false,
            },
        ];
        let win = |id: u64, ws: u64, col: usize| WindowInfo {
            id,
            workspace_id: Some(ws),
            layout: Some(WindowLayout {
                pos_in_scrolling_layout: Some((col, 1)),
            }),
            ..Default::default()
        };
        // eDP-1: [1(ws10)]
        // DP-1:  [2(ws30,c1), 3(ws40,c1), 4(ws40,c2)]
        let windows = vec![win(1, 10, 1), win(2, 30, 1), win(3, 40, 1), win(4, 40, 2)];

        let make_cross = |slot: usize| GlobalDragState {
            window_id: 1,
            source_output: Some("eDP-1".into()),
            source_index: 0,
            target_output: Some("DP-1".into()),
            target_slot: slot,
            target_slot_valid: true,
            only_current_workspace: false,
            ..test_drag_fixture()
        };

        // Slot 0 (before win 2 on non-active ws30) -> workspace_id: Some(30), slot 1
        assert_eq!(
            decide_drag_action(&make_cross(0), &windows, &workspaces, true),
            DragAction::MoveToMonitor {
                output: "DP-1".into(),
                workspace_id: Some(30),
                slot_1based: Some(1),
            }
        );
        // Slot 1 (before win 3 on active ws40) -> workspace_id: None, slot 1
        assert_eq!(
            decide_drag_action(&make_cross(1), &windows, &workspaces, true),
            DragAction::MoveToMonitor {
                output: "DP-1".into(),
                workspace_id: None,
                slot_1based: Some(1),
            }
        );
        // Slot 2 (before win 4 on active ws40) -> workspace_id: None, slot 2
        assert_eq!(
            decide_drag_action(&make_cross(2), &windows, &workspaces, true),
            DragAction::MoveToMonitor {
                output: "DP-1".into(),
                workspace_id: None,
                slot_1based: Some(2),
            }
        );
        // Slot 3 (after win 4 on active ws40) -> workspace_id: None, slot 3
        assert_eq!(
            decide_drag_action(&make_cross(3), &windows, &workspaces, true),
            DragAction::MoveToMonitor {
                output: "DP-1".into(),
                workspace_id: None,
                slot_1based: Some(3),
            }
        );
    }

    #[test]
    fn test_reorder_target() {
        let bounds = [
            ChildBounds { pos: 0, len: 40 },
            ChildBounds { pos: 40, len: 40 },
            ChildBounds { pos: 80, len: 40 },
        ];
        assert_eq!(reorder_target(&bounds, 10, 0), 0);
        assert_eq!(reorder_target(&bounds, 50, 0), 1);
        assert_eq!(reorder_target(&bounds, 100, 0), 2);
        assert_eq!(reorder_target(&bounds, -5, 1), 0);
        assert_eq!(reorder_target(&bounds, 200, 0), 2);
        assert_eq!(reorder_target(&bounds, 40, 0), 1);
        assert_eq!(reorder_target(&[], 10, 0), 0);
        assert_eq!(reorder_target(&bounds[..1], 500, 0), 0);
    }

    #[test]
    fn test_decide_hover_target() {
        let src: Option<String> = Some("eDP-1".to_string());

        assert_eq!(decide_hover_target(Some("eDP-1".to_string()), &src), (false, None));
        assert_eq!(
            decide_hover_target(Some("DP-1".to_string()), &src),
            (true, Some("DP-1".to_string()))
        );
        assert_eq!(decide_hover_target(None, &src), (false, None));
        assert_eq!(
            decide_hover_target(Some("DP-1".to_string()), &None),
            (true, Some("DP-1".to_string()))
        );
    }

    #[test]
    fn test_bar_logical_origin() {
        let mut outputs = HashMap::new();
        outputs.insert(
            "DP-1".to_string(),
            OutputInfo {
                make: None,
                model: None,
                physical_size: None,
                logical: Some(LogicalOutput {
                    x: 1423,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale: Some(1.0),
                }),
            },
        );

        assert_eq!(
            bar_logical_origin("DP-1", &outputs, BarPosition::Left, 50),
            (1423.0, 0.0)
        );
        assert_eq!(
            bar_logical_origin("DP-1", &outputs, BarPosition::Top, 50),
            (1423.0, 0.0)
        );
        assert_eq!(
            bar_logical_origin("DP-1", &outputs, BarPosition::Right, 50),
            (3293.0, 0.0)
        );
        assert_eq!(
            bar_logical_origin("DP-1", &outputs, BarPosition::Bottom, 50),
            (1423.0, 1030.0)
        );
        assert_eq!(
            bar_logical_origin("nonexistent", &outputs, BarPosition::Left, 50),
            (0.0, 0.0)
        );
    }

    #[test]
    fn test_find_output_at_point() {
        let mut outputs = HashMap::new();
        outputs.insert(
            "eDP-1".to_string(),
            OutputInfo {
                make: None,
                model: None,
                physical_size: None,
                logical: Some(LogicalOutput {
                    x: 0,
                    y: 0,
                    width: 1422,
                    height: 800,
                    scale: Some(1.35),
                }),
            },
        );
        outputs.insert(
            "DP-1".to_string(),
            OutputInfo {
                make: None,
                model: None,
                physical_size: None,
                logical: Some(LogicalOutput {
                    x: 1423,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale: Some(1.0),
                }),
            },
        );

        assert_eq!(find_output_at_point(500.0, 300.0, &outputs), Some("eDP-1".to_string()));
        assert_eq!(find_output_at_point(1500.0, 300.0, &outputs), Some("DP-1".to_string()));
        assert!(find_output_at_point(1422.5, 300.0, &outputs).is_some());
        assert_eq!(find_output_at_point(-100.0, 300.0, &outputs), Some("eDP-1".to_string()));
        assert_eq!(find_output_at_point(4000.0, 300.0, &outputs), Some("DP-1".to_string()));
        assert_eq!(find_output_at_point(100.0, 100.0, &HashMap::new()), None);
    }

    #[test]
    fn test_right_to_left_drag_hover_behavior() {
        let mut outputs = HashMap::new();
        outputs.insert(
            "eDP-1".to_string(),
            OutputInfo {
                make: Some("PanelMaker".to_string()),
                model: Some("0x0100".to_string()),
                physical_size: Some([340, 190]),
                logical: Some(LogicalOutput {
                    x: 0,
                    y: 0,
                    width: 1422,
                    height: 800,
                    scale: Some(1.35),
                }),
            },
        );
        outputs.insert(
            "DP-1".to_string(),
            OutputInfo {
                make: Some("DisplayVendor".to_string()),
                model: Some("EXT-27".to_string()),
                physical_size: Some([600, 340]),
                logical: Some(LogicalOutput {
                    x: 1423,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale: Some(1.0),
                }),
            },
        );

        let right_src = Some("DP-1".to_string());

        let ((gx_home, gy_home), hover_home) =
            map_root_to_niri(25.0, 50.0, &right_src, &outputs, BarPosition::Left, 50);
        assert_eq!(gx_home, 1448.0);
        assert_eq!(gy_home, 50.0);
        assert_eq!(hover_home, Some("DP-1".to_string()));
        assert_eq!(decide_hover_target(hover_home, &right_src), (false, None));

        let ((gx_left, gy_left), hover_left) =
            map_root_to_niri(-423.0, 50.0, &right_src, &outputs, BarPosition::Left, 50);
        assert_eq!(gx_left, 1000.0);
        assert_eq!(gy_left, 50.0);
        assert_eq!(hover_left, Some("eDP-1".to_string()));
        assert_eq!(
            decide_hover_target(hover_left, &right_src),
            (true, Some("eDP-1".to_string()))
        );

        let left_src = Some("eDP-1".to_string());
        let ((gx_left_home, _), hover_left_home) =
            map_root_to_niri(25.0, 50.0, &left_src, &outputs, BarPosition::Left, 50);
        assert_eq!(gx_left_home, 25.0);
        assert_eq!(hover_left_home, Some("eDP-1".to_string()));
        assert_eq!(decide_hover_target(hover_left_home, &left_src), (false, None));

        let ((gx_right, _), hover_right) = map_root_to_niri(1500.0, 50.0, &left_src, &outputs, BarPosition::Left, 50);
        assert_eq!(gx_right, 1500.0);
        assert_eq!(hover_right, Some("DP-1".to_string()));
        assert_eq!(
            decide_hover_target(hover_right, &left_src),
            (true, Some("DP-1".to_string()))
        );
    }

    #[test]
    fn test_drag_controller_isolation_and_lifecycle() {
        let a = DragController::new();
        let b = DragController::new();
        let state = Mutex::new(AppState::default());

        a.begin_press(10, Some("eDP-1".into()), 0, true, (1.0, 2.0), (1.0, 2.0));
        assert_eq!(a.active_window_id(), Some(10));
        assert_eq!(b.active_window_id(), None);

        assert!(a.is_dragging_or_activate_test(10, true));
        a.begin_press(20, Some("eDP-1".into()), 1, true, (5.0, 5.0), (5.0, 5.0));
        assert_eq!(a.active_window_id(), Some(10));

        a.set_cross_monitor_preview_slot(10, 2);
        a.store_position(10, 1500.0, 40.0, Some("DP-1".into()));
        assert!(!a.snapshot().unwrap().target_slot_valid);
        a.set_cross_monitor_preview_slot(10, 3);
        a.store_position(10, 1510.0, 42.0, Some("DP-1".into()));
        assert!(a.snapshot().unwrap().target_slot_valid);

        assert!(!a.cancel_window(99));
        assert_eq!(a.active_window_id(), Some(10));

        assert!(a.cancel_window(10));
        assert_eq!(a.active_window_id(), None);
        a.begin_press(20, Some("eDP-1".into()), 1, true, (5.0, 5.0), (5.0, 5.0));
        assert!(!a.should_cleanup_cancel());

        assert!(a.cancel_window(20));
        assert!(a.should_cleanup_cancel());
        assert!(!a.should_cleanup_cancel());

        assert!(!a.cancel_active());
        a.begin_press(30, Some("eDP-1".into()), 0, true, (0.0, 0.0), (0.0, 0.0));
        assert!(a.cancel_active());
        assert_eq!(a.active_window_id(), None);

        assert!(!a.finish_drag(40, &state, false));
        a.begin_press(40, Some("eDP-1".into()), 0, true, (0.0, 0.0), (0.0, 0.0));
        assert!(a.finish_drag(40, &state, false));
        assert!(!a.finish_drag(40, &state, false));
    }

    #[test]
    fn test_find_output_at_point_tie_break_is_deterministic() {
        for _ in 0..20 {
            let mut outputs = HashMap::new();
            outputs.insert(
                "HDMI-A-1".to_string(),
                OutputInfo {
                    make: None,
                    model: None,
                    physical_size: None,
                    logical: Some(LogicalOutput {
                        x: 1000,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        scale: None,
                    }),
                },
            );
            outputs.insert(
                "DP-1".to_string(),
                OutputInfo {
                    make: None,
                    model: None,
                    physical_size: None,
                    logical: Some(LogicalOutput {
                        x: 0,
                        y: 0,
                        width: 1000,
                        height: 1080,
                        scale: None,
                    }),
                },
            );
            assert_eq!(find_output_at_point(1000.0, 1085.0, &outputs).as_deref(), Some("DP-1"));
        }
    }
}

use gdk::prelude::MonitorExt;
use std::collections::HashMap;

use crate::niri::model::OutputInfo;

/// Tolerances for monitor↔output matching. GDK and Niri disagree by a few
/// px/mm on fractional scale / overscan setups, so exact equality is wrong.
pub const GEOMETRY_TOLERANCE_PX: i32 = 30;
pub const PHYSICAL_TOLERANCE_MM: i32 = 10;

/// GTK-free fingerprint so output matching is unit-testable without a display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorFingerprint {
    pub connector: Option<String>,
    pub x: i32,
    pub y: i32,
    pub make: Option<String>,
    pub model: Option<String>,
    pub w_mm: i32,
    pub h_mm: i32,
}

fn fuzzy_match(candidate: Option<&str>, target_lower: &str) -> bool {
    let low = candidate.unwrap_or_default().to_lowercase();
    !low.is_empty() && (target_lower.contains(&low) || low.contains(target_lower))
}

/// Pure output matching (steps 0-6). `single_monitor_system` gates the
/// single-output fallback so tests don't need `gdk::Display`.
pub fn match_output_for_monitor(
    fp: &MonitorFingerprint,
    outputs: &HashMap<String, OutputInfo>,
    single_monitor_system: bool,
) -> Option<String> {
    // 0. Exact Wayland connector name match (e.g. "DP-1", "eDP-1").
    // Disambiguates identical monitors and overlapping layouts deterministically.
    if let Some(ref conn) = fp.connector {
        if outputs.contains_key(conn) {
            return Some(conn.clone());
        }
    }

    // 1. Logical geometry match. Candidates, not first-hit: overlapping
    // outputs (mirrored `position x=0 y=0` pairs, or a hotplug transient)
    // match the same point, and `HashMap` order is random — returning the
    // first hit would flap between outputs across restarts. A unique hit
    // returns immediately; multiple hits fall through so physical / make /
    // model disambiguate below.
    let mut geo_hits: Vec<String> = Vec::new();
    for (name, out) in outputs {
        if let Some(ref logical) = out.logical {
            let scale = logical.scale.unwrap_or(1.0);
            let matches_logical =
                (fp.x - logical.x).abs() <= GEOMETRY_TOLERANCE_PX && (fp.y - logical.y).abs() <= GEOMETRY_TOLERANCE_PX;
            let phys_x = (logical.x as f64 * scale).round() as i32;
            let phys_y = (logical.y as f64 * scale).round() as i32;
            let matches_scaled =
                (fp.x - phys_x).abs() <= GEOMETRY_TOLERANCE_PX && (fp.y - phys_y).abs() <= GEOMETRY_TOLERANCE_PX;
            if matches_logical || matches_scaled {
                geo_hits.push(name.clone());
            }
        }
    }
    if geo_hits.len() == 1 {
        return geo_hits.into_iter().next();
    }

    // Deterministic candidate pool for the steps below: ambiguous geometry
    // restricts matching to the tied outputs; otherwise all outputs apply.
    // Sorted so multi-match steps can't flap on `HashMap` order.
    let mut pool: Vec<String> = if geo_hits.is_empty() {
        outputs.keys().cloned().collect()
    } else {
        geo_hits.clone()
    };
    pool.sort();

    // 2. Physical size match (fallback for unpositioned/offset setups)
    if fp.w_mm > 0 && fp.h_mm > 0 {
        for name in &pool {
            if let Some(out) = outputs.get(name) {
                if let Some(phys) = out.physical_size {
                    if (fp.w_mm - phys[0]).abs() <= PHYSICAL_TOLERANCE_MM
                        && (fp.h_mm - phys[1]).abs() <= PHYSICAL_TOLERANCE_MM
                    {
                        return Some(name.clone());
                    }
                }
            }
        }
    }

    // 3. Make & Model match (case-insensitive fuzzy/substring)
    if let (Some(g_make), Some(g_model)) = (&fp.make, &fp.model) {
        let g_make_low = g_make.to_lowercase();
        let g_model_low = g_model.to_lowercase();

        for name in &pool {
            let out = &outputs[name];
            if fuzzy_match(out.make.as_deref(), &g_make_low) && fuzzy_match(out.model.as_deref(), &g_model_low) {
                return Some(name.clone());
            }
        }
    }

    // 4. Model-only match
    if let Some(g_model) = &fp.model {
        let g_model_low = g_model.to_lowercase();
        for name in &pool {
            if fuzzy_match(outputs[name].model.as_deref(), &g_model_low) {
                return Some(name.clone());
            }
        }
    }

    // 5. Single-output fallback ONLY when exactly 1 monitor is attached to the system
    if single_monitor_system && outputs.len() == 1 {
        if let Some(name) = outputs.keys().next() {
            return Some(name.clone());
        }
    }

    // 6. Ambiguous geometry with nothing stricter matching (overlapping
    // outputs no physical/make/model step could tell apart, e.g. identical
    // mirrored twins): deterministic sorted-first instead of `HashMap`-order
    // flap. Debug-logged; this should be unreachable on sane layouts.
    if !geo_hits.is_empty() {
        geo_hits.sort();
        log_debug!(
            "niri",
            "Ambiguous monitor match for ({},{}), candidates {geo_hits:?}",
            fp.x,
            fp.y
        );
        return geo_hits.into_iter().next();
    }

    None
}

pub fn detect_monitor_output(monitor: &gdk::Monitor, outputs: &HashMap<String, OutputInfo>) -> Option<String> {
    let geom = monitor.geometry();
    let fp = MonitorFingerprint {
        connector: monitor.connector().map(|s| s.to_string()),
        x: geom.x(),
        y: geom.y(),
        make: monitor.manufacturer().map(|s| s.to_string()),
        model: monitor.model().map(|s| s.to_string()),
        w_mm: monitor.width_mm(),
        h_mm: monitor.height_mm(),
    };
    let single = if outputs.len() == 1 {
        gdk::Display::default()
            .map(|d| crate::monitor::display_monitors(&d).len() == 1)
            .unwrap_or(false)
    } else {
        false
    };
    match_output_for_monitor(&fp, outputs, single)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::niri::model::LogicalOutput;

    fn test_output(logical: Option<LogicalOutput>, make: &str, model: &str) -> OutputInfo {
        OutputInfo {
            make: if make.is_empty() { None } else { Some(make.into()) },
            model: if model.is_empty() { None } else { Some(model.into()) },
            physical_size: None,
            logical,
        }
    }

    fn logical_output(x: i32, y: i32, scale: f64) -> LogicalOutput {
        LogicalOutput {
            x,
            y,
            width: 1920,
            height: 1080,
            scale: Some(scale),
        }
    }

    #[test]
    fn test_match_output_logical_geometry() {
        let mut outputs = HashMap::new();
        outputs.insert(
            "DP-1".into(),
            test_output(Some(logical_output(1920, 0, 1.0)), "ExampleVendorA", "Model-27"),
        );
        let fp = MonitorFingerprint {
            connector: None,
            x: 1925,
            y: 5,
            make: None,
            model: None,
            w_mm: 0,
            h_mm: 0,
        };
        assert_eq!(match_output_for_monitor(&fp, &outputs, false), Some("DP-1".to_string()));
    }

    #[test]
    fn test_match_output_scaled_geometry() {
        let mut outputs = HashMap::new();
        outputs.insert("eDP-1".into(), test_output(Some(logical_output(0, 0, 2.0)), "", ""));
        let fp = MonitorFingerprint {
            connector: None,
            x: 2,
            y: -3,
            make: None,
            model: None,
            w_mm: 0,
            h_mm: 0,
        };
        assert_eq!(
            match_output_for_monitor(&fp, &outputs, false),
            Some("eDP-1".to_string())
        );
    }

    #[test]
    fn test_match_output_physical_and_model_fallbacks() {
        let mut outputs = HashMap::new();
        let mut out = test_output(None, "ExampleVendorA", "Model-27");
        out.physical_size = Some([600, 340]);
        outputs.insert("DP-1".into(), out);

        let fp_phys = MonitorFingerprint {
            connector: None,
            x: 9999,
            y: 9999,
            make: Some("Other".into()),
            model: Some("Other".into()),
            w_mm: 605,
            h_mm: 335,
        };
        assert_eq!(
            match_output_for_monitor(&fp_phys, &outputs, false),
            Some("DP-1".to_string())
        );

        let fp_mm = MonitorFingerprint {
            connector: None,
            x: 9999,
            y: 9999,
            make: Some("EXAMPLEVENDORA".into()),
            model: Some("examplevendora model-27".into()),
            w_mm: 100,
            h_mm: 100,
        };
        assert_eq!(
            match_output_for_monitor(&fp_mm, &outputs, false),
            Some("DP-1".to_string())
        );
    }

    #[test]
    fn test_match_output_single_fallback_gated() {
        let mut outputs = HashMap::new();
        outputs.insert("DP-1".into(), test_output(None, "", ""));
        let fp = MonitorFingerprint {
            connector: None,
            x: 9999,
            y: 9999,
            make: None,
            model: None,
            w_mm: 0,
            h_mm: 0,
        };
        assert_eq!(match_output_for_monitor(&fp, &outputs, true), Some("DP-1".to_string()));
        assert_eq!(match_output_for_monitor(&fp, &outputs, false), None);
    }

    #[test]
    fn test_match_output_overlapping_disambiguated() {
        let mut outputs = HashMap::new();
        let mut laptop = test_output(Some(logical_output(0, 0, 1.35)), "PanelMaker", "0x0100");
        laptop.physical_size = Some([340, 190]);
        outputs.insert("eDP-1".into(), laptop);
        let mut external = test_output(Some(logical_output(0, 0, 1.0)), "DisplayVendor", "EXT-27");
        external.physical_size = Some([600, 340]);
        outputs.insert("DP-1".into(), external);

        let fp_external = MonitorFingerprint {
            connector: None,
            x: 5,
            y: 5,
            make: Some("DisplayVendor".into()),
            model: Some("EXT-27".into()),
            w_mm: 600,
            h_mm: 340,
        };
        for _ in 0..10 {
            assert_eq!(
                match_output_for_monitor(&fp_external, &outputs, false),
                Some("DP-1".to_string())
            );
        }

        let fp_laptop = MonitorFingerprint {
            connector: None,
            x: 5,
            y: 5,
            make: Some("PanelMaker".into()),
            model: Some("0x0100".into()),
            w_mm: 340,
            h_mm: 190,
        };
        for _ in 0..10 {
            assert_eq!(
                match_output_for_monitor(&fp_laptop, &outputs, false),
                Some("eDP-1".to_string())
            );
        }
    }

    #[test]
    fn test_match_output_identical_twins_deterministic() {
        let mut outputs = HashMap::new();
        for name in ["DP-2", "DP-1"] {
            let mut out = test_output(Some(logical_output(0, 0, 1.0)), "Same", "Same");
            out.physical_size = Some([600, 340]);
            outputs.insert(name.into(), out);
        }
        let fp = MonitorFingerprint {
            connector: None,
            x: 5,
            y: 5,
            make: Some("Same".into()),
            model: Some("Same".into()),
            w_mm: 600,
            h_mm: 340,
        };
        for _ in 0..10 {
            assert_eq!(match_output_for_monitor(&fp, &outputs, false), Some("DP-1".to_string()));
        }

        // Exact connector match picks DP-2 even when geometry/make/model are identical.
        let fp_dp2 = MonitorFingerprint {
            connector: Some("DP-2".into()),
            ..fp
        };
        assert_eq!(
            match_output_for_monitor(&fp_dp2, &outputs, false),
            Some("DP-2".to_string())
        );

        // Unknown connector falls back to heuristics.
        let fp_unknown_conn = MonitorFingerprint {
            connector: Some("HDMI-A-9".into()),
            ..fp_dp2
        };
        assert_eq!(
            match_output_for_monitor(&fp_unknown_conn, &outputs, false),
            Some("DP-1".to_string())
        );
    }

    #[test]
    fn test_fuzzy_match_helper() {
        assert!(fuzzy_match(Some("DisplayVendor"), "display"));
        assert!(fuzzy_match(Some("PanelMaker"), "panelmaker ultra"));
        assert!(!fuzzy_match(Some(""), "panel"));
        assert!(!fuzzy_match(None, "panel"));
        assert!(!fuzzy_match(Some("VendorA"), "vendorb"));
    }
}

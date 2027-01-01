mod asar;
mod desktop;
mod exe;
mod pixbuf;

pub use desktop::preload_desktop_entries_async;
pub use exe::warm_window_icons_off_thread;
pub use pixbuf::RawIconPixmap;

use desktop::find_app_icon;
use exe::{app_id_exe_cache, load_pixbuf_from_exe_path, load_pixbuf_from_pid};
use gdk_pixbuf::Pixbuf;
use gtk::prelude::*;
use gtk::Image;
use pixbuf::{load_normalized_file_pixbuf_cached, normalize_pixbuf_to_size, pixmap_to_pixbuf};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Sanitize a D-Bus/tray icon name: reject absolute paths from untrusted
/// sources, path separators, `..`, NUL, and overlong names. Returns the
/// basename-safe name or `None`.
pub fn sanitize_icon_name(name: &str) -> Option<String> {
    if name.is_empty() || name.len() > 128 || name.contains('\0') {
        return None;
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return None;
    }
    Some(name.to_string())
}

/// Look up `key` (or its `_`-delimited prefix) in `APP_ID_EXE_CACHE`.
fn lookup_cached_exe_pixbuf(safe_key: &str, size: i32) -> Option<Pixbuf> {
    let lower = safe_key.to_lowercase();
    let prefix = lower.split('_').next().unwrap_or("");
    for cand in [lower.as_str(), prefix] {
        if cand.is_empty() {
            continue;
        }
        let cached_exe = {
            let map = crate::util::lock(app_id_exe_cache());
            map.get(cand).cloned().flatten()
        };
        if let Some(exe_path) = cached_exe {
            if let Some(pb) = load_pixbuf_from_exe_path(&exe_path, cand, size) {
                return Some(pb);
            }
        }
    }
    None
}

/// Unified icon request describing the target asset and resolution context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IconRequest<'a> {
    /// Window on the taskbar or drag preview
    Window { app_id: &'a str, pid: Option<u32> },
    /// StatusNotifierItem system tray item
    Tray {
        name: Option<&'a str>,
        pixmap: Option<&'a [RawIconPixmap]>,
        theme_path: Option<&'a str>,
        id: &'a str,
    },
}

fn resolve_via_desktop_and_xdg<T>(
    safe_key: &str,
    find_desktop: impl FnOnce(&str) -> Option<String>,
    resolve_xdg: impl Fn(&str) -> Option<PathBuf>,
    load: impl Fn(&Path) -> Option<T>,
) -> Option<T> {
    // 3b. Resolve via desktop entries
    let resolved = find_desktop(safe_key);
    if let Some(ref res) = resolved {
        let res_path = Path::new(res);
        let candidate = if res_path.is_absolute() && res_path.is_file() {
            Some(res_path.to_path_buf())
        } else {
            resolve_xdg(res)
        };
        if let Some(path) = candidate {
            if let Some(loaded) = load(&path) {
                return Some(loaded);
            }
        }
    }

    // 3c. Direct XDG icon lookup (resolve_xdg_icon checks exact + lowercased name)
    if resolved.as_deref() != Some(safe_key) {
        if let Some(path) = resolve_xdg(safe_key) {
            if let Some(loaded) = load(&path) {
                return Some(loaded);
            }
        }
    }

    None
}

fn valid_direct_path(raw: &str) -> Option<&Path> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains("..") || trimmed.contains('\0') {
        return None;
    }
    let p = Path::new(trimmed);
    (p.is_absolute() && p.is_file()).then_some(p)
}

fn valid_theme_dir(raw: &str) -> Option<&Path> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains("..") || trimmed.contains('\0') {
        return None;
    }
    let p = Path::new(trimmed);
    (p.is_absolute() && p.is_dir()).then_some(p)
}

/// Pixels a tray item delivered over D-Bus, normalized to `size`.
fn inline_pixmap(req: &IconRequest, size: i32) -> Option<Pixbuf> {
    match req {
        IconRequest::Tray {
            pixmap: Some(pixmaps), ..
        } => pixmap_to_pixbuf(pixmaps).map(|pb| normalize_pixbuf_to_size(pb, size)),
        _ => None,
    }
}

/// Single Source of Truth (SSOT) for resolving any icon request (taskbar window or tray item)
/// to a normalized square `Pixbuf` without spawning `GtkIconTheme` or `libglycin`.
///
/// Blocking disk I/O: private so that widgets can only reach it through [`update_image`],
/// which runs it off the GTK thread.
fn resolve_icon_pixbuf(req: &IconRequest, target_size: i32) -> Option<Pixbuf> {
    let size = pixbuf::clamp_icon_size(target_size, 32);

    // 1. Direct ARGB32 pixmap stream from D-Bus StatusNotifierItem
    if let Some(pb) = inline_pixmap(req, size) {
        return Some(pb);
    }

    // 2. Direct absolute file path check (uniformly rejects `..` and `\0`)
    let direct_path = match req {
        IconRequest::Window { app_id, .. } => valid_direct_path(app_id),
        IconRequest::Tray { name: Some(n), .. } => valid_direct_path(n),
        _ => None,
    };
    let load_norm = |p: &Path| load_normalized_file_pixbuf_cached(p, size);

    if let Some(p) = direct_path {
        if let Some(pb) = load_norm(p) {
            return Some(pb);
        }
    }

    // 3. Extract resolution parameters
    let (primary_key, fallback_key, pid, theme_path) = match req {
        IconRequest::Window { app_id, pid } => (sanitize_icon_name(app_id), None, *pid, None),
        IconRequest::Tray {
            name, theme_path, id, ..
        } => {
            let primary = name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(sanitize_icon_name);
            let fallback = sanitize_icon_name(id.trim());
            let tp = theme_path.and_then(valid_theme_dir);
            (primary, fallback, None, tp)
        }
    };

    let resolve_key = |safe_key: &str| -> Option<Pixbuf> {
        // 3a. Custom theme directory search (for tray items)
        if let Some(dir) = theme_path {
            for ext in &["", ".png", ".svg", ".ico", ".xpm", ".tga"] {
                let candidate = dir.join(format!("{safe_key}{ext}"));
                if candidate.is_file() {
                    if let Some(pb) = load_norm(&candidate) {
                        return Some(pb);
                    }
                }
            }
            let xdg_dirs = [dir.to_path_buf(), dir.join("icons")];
            if let Some(cand) = desktop::resolve_xdg_icon_in_dirs(safe_key, &xdg_dirs) {
                if let Some(pb) = load_norm(&cand) {
                    return Some(pb);
                }
            }
        }

        // 3b & 3c. Resolve via desktop entries, then direct XDG icon lookup
        if let Some(pb) = resolve_via_desktop_and_xdg(safe_key, find_app_icon, desktop::resolve_xdg_icon, load_norm) {
            return Some(pb);
        }

        // 3d. Process executable directory / Electron .asar heuristic
        if let Some(p) = pid {
            if let Some(square) = load_pixbuf_from_pid(p, safe_key, size) {
                return Some(square);
            }
        } else if let Some(square) = lookup_cached_exe_pixbuf(safe_key, size) {
            return Some(square);
        }

        None
    };

    if let Some(ref k) = primary_key {
        if let Some(pb) = resolve_key(k) {
            return Some(pb);
        }
    }
    if let Some(ref fk) = fallback_key {
        if let Some(pb) = resolve_key(fk) {
            return Some(pb);
        }
    }

    None
}

/// Owned, disk-backed part of an [`IconRequest`], movable to the blocking thread.
#[derive(Clone, PartialEq, Eq, Hash)]
enum OwnedIconRequest {
    Window {
        app_id: String,
        pid: Option<u32>,
    },
    Tray {
        name: Option<String>,
        theme_path: Option<String>,
        id: String,
    },
}

impl OwnedIconRequest {
    fn new(req: &IconRequest) -> Self {
        match *req {
            IconRequest::Window { app_id, pid } => Self::Window {
                app_id: app_id.to_string(),
                pid,
            },
            IconRequest::Tray {
                name, theme_path, id, ..
            } => Self::Tray {
                name: name.map(str::to_string),
                theme_path: theme_path.map(str::to_string),
                id: id.to_string(),
            },
        }
    }

    fn borrowed(&self) -> IconRequest<'_> {
        match self {
            Self::Window { app_id, pid } => IconRequest::Window { app_id, pid: *pid },
            Self::Tray { name, theme_path, id } => IconRequest::Tray {
                name: name.as_deref(),
                pixmap: None,
                theme_path: theme_path.as_deref(),
                id,
            },
        }
    }
}

/// Decoded pixels that can cross threads (`Pixbuf` cannot).
struct IconPixels {
    bytes: glib::Bytes,
    width: i32,
    height: i32,
    stride: usize,
    has_alpha: bool,
}

impl IconPixels {
    fn new(pb: &Pixbuf) -> Self {
        Self {
            bytes: pb.read_pixel_bytes(),
            width: pb.width(),
            height: pb.height(),
            stride: pb.rowstride() as usize,
            has_alpha: pb.has_alpha(),
        }
    }

    fn into_texture(self) -> gdk::Texture {
        let format = if self.has_alpha {
            gdk::MemoryFormat::R8g8b8a8
        } else {
            gdk::MemoryFormat::R8g8b8
        };
        gdk::MemoryTexture::new(self.width, self.height, format, &self.bytes, self.stride).upcast()
    }
}

const MAX_SHOWN_TEXTURES: usize = 128;

thread_local! {
    /// Last texture shown per request, so a rebuilt button paints at once
    /// instead of blinking while its icon is re-resolved.
    static SHOWN: RefCell<HashMap<(OwnedIconRequest, i32), gdk::Texture>> = RefCell::new(HashMap::new());
    /// Newest in-flight request per image (keyed by address); older results are dropped.
    static PENDING: RefCell<HashMap<usize, u64>> = RefCell::new(HashMap::new());
    static NEXT_TOKEN: Cell<u64> = const { Cell::new(0) };
}

fn image_key(img: &Image) -> usize {
    img.as_ptr() as usize
}

/// Update a `gtk::Image` for any `IconRequest` with HiDPI scaling and generic fallback.
///
/// Lookups touch `.desktop` files, icon themes, `/proc` and `.asar` archives, so they run on
/// the blocking thread; the image keeps its current content until the result arrives.
fn update_image(img: &Image, req: &IconRequest, logical_size: i32, scale_factor: i32) {
    let size = if logical_size <= 0 { 32 } else { logical_size };
    let target_size = size.saturating_mul(scale_factor.max(1)).min(512);
    img.set_pixel_size(size);

    // Pixels delivered over D-Bus need no I/O.
    if let Some(pb) = inline_pixmap(req, target_size) {
        PENDING.with_borrow_mut(|p| p.remove(&image_key(img)));
        img.set_paintable(Some(&IconPixels::new(&pb).into_texture()));
        return;
    }

    let key = (OwnedIconRequest::new(req), target_size);
    if let Some(texture) = SHOWN.with_borrow(|shown| shown.get(&key).cloned()) {
        img.set_paintable(Some(&texture));
    }

    let token = NEXT_TOKEN.get();
    NEXT_TOKEN.set(token + 1);
    let addr = image_key(img);
    PENDING.with_borrow_mut(|p| p.insert(addr, token));

    let owned = key.0.clone();
    let job = crate::runtime::spawn_blocking(move || {
        resolve_icon_pixbuf(&owned.borrowed(), target_size)
            .or_else(|| pixbuf::fallback_executable_pixbuf(target_size))
            .map(|pb| IconPixels::new(&pb))
    });
    let img = img.downgrade();
    glib::MainContext::default().spawn_local(async move {
        let pixels = job.await.ok().flatten();
        let is_newest = PENDING.with_borrow_mut(|p| {
            let newest = p.get(&addr) == Some(&token);
            if newest {
                p.remove(&addr);
            }
            newest
        });
        let (true, Some(pixels), Some(img)) = (is_newest, pixels, img.upgrade()) else {
            return;
        };
        let texture = pixels.into_texture();
        SHOWN.with_borrow_mut(|shown| {
            if shown.len() >= MAX_SHOWN_TEXTURES {
                shown.clear();
            }
            shown.insert(key, texture.clone());
        });
        img.set_paintable(Some(&texture));
    });
}

/// Run the main loop until `img` has no icon lookup in flight.
#[cfg(test)]
pub(crate) fn settle_icon(img: &Image) {
    let ctx = glib::MainContext::default();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while PENDING.with_borrow(|p| p.contains_key(&image_key(img))) {
        assert!(std::time::Instant::now() < deadline, "icon lookup did not finish");
        ctx.iteration(false);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Create a new `gtk::Image` representing an application, properly scaled for HiDPI.
#[cfg(test)]
pub fn create_app_image(app_id: &str, logical_size: i32, scale_factor: i32) -> Image {
    create_app_image_with_pid(app_id, None, logical_size, scale_factor)
}

/// Create a new `gtk::Image` representing an application with optional process `pid` fallback.
pub fn create_app_image_with_pid(app_id: &str, pid: Option<u32>, logical_size: i32, scale_factor: i32) -> Image {
    let img = Image::new();
    img.set_halign(gtk::Align::Center);
    img.set_valign(gtk::Align::Center);
    update_app_image_with_pid(&img, app_id, pid, logical_size, scale_factor);
    img
}

/// Update an existing `gtk::Image` widget for an application with optional process `pid` fallback.
pub fn update_app_image_with_pid(img: &Image, app_id: &str, pid: Option<u32>, logical_size: i32, scale_factor: i32) {
    update_image(img, &IconRequest::Window { app_id, pid }, logical_size, scale_factor);
}

/// Update an existing `gtk::Image` widget for a StatusNotifierItem tray item.
pub fn update_tray_image(
    image: &Image,
    icon_name: Option<&str>,
    icon_pixmap: Option<&[RawIconPixmap]>,
    icon_theme_path: Option<&str>,
    id: &str,
    icon_size: i32,
    scale_factor: i32,
) {
    update_image(
        image,
        &IconRequest::Tray {
            name: icon_name,
            pixmap: icon_pixmap,
            theme_path: icon_theme_path,
            id,
        },
        icon_size,
        scale_factor,
    );
}

/// Resolve tray icon pixbuf from all StatusNotifierItem sources.
#[cfg(test)]
pub fn resolve_tray_pixbuf_scaled(
    icon_name: Option<&str>,
    icon_pixmap: Option<&[RawIconPixmap]>,
    icon_theme_path: Option<&str>,
    id: &str,
    target_size: i32,
) -> Option<Pixbuf> {
    let size = pixbuf::clamp_icon_size(target_size, 22);
    resolve_icon_pixbuf(
        &IconRequest::Tray {
            name: icon_name,
            pixmap: icon_pixmap,
            theme_path: icon_theme_path,
            id,
        },
        size,
    )
}

#[cfg(test)]
pub(crate) mod tests_common {
    use std::fs;
    use std::path::Path;

    pub(crate) use crate::util::TestTempDir;

    pub(crate) fn write_test_png(path: &Path, w: i32, h: i32) {
        let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, w, h).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        ctx.set_source_rgba(0.2, 0.4, 0.8, 1.0);
        ctx.paint().unwrap();
        let mut file = fs::File::create(path).unwrap();
        surf.write_to_png(&mut file).unwrap();
    }

    pub(crate) fn build_fake_asar(files_json: &str, payload: &[u8]) -> Vec<u8> {
        let str_len = files_json.len() as u32;
        let padded_str_len = (str_len + 3) & !3;
        let u2 = 4 + padded_str_len;
        let u1 = 4 + u2;
        let mut out = Vec::new();
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&u1.to_le_bytes());
        out.extend_from_slice(&u2.to_le_bytes());
        out.extend_from_slice(&str_len.to_le_bytes());
        out.extend_from_slice(files_json.as_bytes());
        out.resize(16 + padded_str_len as usize, 0);
        out.extend_from_slice(payload);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tests_common::{write_test_png, TestTempDir};

    #[test]
    fn test_sanitize_icon_name() {
        assert_eq!(
            sanitize_icon_name("example-browser"),
            Some("example-browser".to_string())
        );
        assert_eq!(sanitize_icon_name(""), None);
        assert_eq!(sanitize_icon_name("/etc/passwd"), None);
        assert_eq!(sanitize_icon_name("../x"), None);
        assert_eq!(sanitize_icon_name("a/b"), None);
        assert_eq!(sanitize_icon_name(&"x".repeat(200)), None);
    }

    #[test]
    fn test_resolve_tray_pixbuf_rejects_path_traversal_in_theme_path() {
        let parent_dir = TestTempDir::new("traversal");
        let sub_dir = parent_dir.join("theme_subdir");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let outside_icon = parent_dir.join("outside_secret.png");

        write_test_png(&outside_icon, 22, 22);

        let res = resolve_tray_pixbuf_scaled(Some("../outside_secret"), None, Some(sub_dir.to_str().unwrap()), "", 22);

        assert!(
            res.is_none(),
            "resolve_tray_pixbuf_scaled must reject '../' path traversal in icon_name"
        );
    }

    #[test]
    fn test_create_app_image_theme_icon() {
        crate::util::run_gtk_test(|| {
            let dir = TestTempDir::new("app_img");
            let png = dir.join("app.png");
            write_test_png(&png, 64, 64);
            let img = create_app_image(png.to_str().unwrap(), 32, 2);
            settle_icon(&img);
            assert_eq!(img.storage_type(), gtk::ImageType::Paintable);
            assert_eq!(img.pixel_size(), 32);
        });
    }

    #[test]
    fn test_icon_lookup_never_runs_on_gtk_thread_and_newest_request_wins() {
        crate::util::run_gtk_test(|| {
            let dir = TestTempDir::new("async_icon");
            let (first, second) = (dir.join("first.png"), dir.join("second.png"));
            write_test_png(&first, 64, 64);
            write_test_png(&second, 64, 64);

            // Nothing is drawn synchronously: the lookup happens elsewhere.
            let img = create_app_image(first.to_str().unwrap(), 20, 1);
            assert!(img.paintable().is_none(), "icon lookup must not block the GTK thread");
            assert_eq!(img.pixel_size(), 20, "layout size must be reserved while loading");

            // A later request (2x, so 40px) supersedes the one still in flight.
            update_app_image_with_pid(&img, second.to_str().unwrap(), None, 20, 2);
            settle_icon(&img);
            let ctx = glib::MainContext::default();
            while ctx.pending() {
                ctx.iteration(false);
            }
            assert_eq!(img.paintable().unwrap().intrinsic_width(), 40);

            // A rebuilt button paints the known icon immediately.
            let rebuilt = create_app_image(second.to_str().unwrap(), 20, 2);
            assert!(rebuilt.paintable().is_some(), "known icons must not blink");
            settle_icon(&rebuilt);
        });
    }

    #[test]
    fn test_resolve_tray_pixbuf_scaled() {
        let pixmaps = vec![RawIconPixmap {
            width: 48,
            height: 48,
            pixels: vec![255; 48 * 48 * 4],
        }];
        let pb = resolve_tray_pixbuf_scaled(None, Some(&pixmaps), None, "test-app", 44);
        assert!(pb.is_some());
        let p = pb.unwrap();
        assert_eq!(p.width(), 44);
        assert_eq!(p.height(), 44);
    }

    #[test]
    fn test_update_tray_image_with_icon_theme_path() {
        crate::util::run_gtk_test(|| {
            let temp_dir = TestTempDir::new("tray");
            let test_icon_path = temp_dir.join("toolbox-tray-color.png");

            write_test_png(&test_icon_path, 22, 22);

            let img = Image::new();
            update_tray_image(
                &img,
                Some("toolbox-tray-color"),
                None,
                Some(temp_dir.to_str().unwrap()),
                "toolbox",
                22,
                1,
            );

            settle_icon(&img);
            assert_eq!(
                img.storage_type(),
                gtk::ImageType::Paintable,
                "Expected Paintable from icon_theme_path, but got {:?}",
                img.storage_type()
            );
        });
    }

    #[test]
    fn test_load_pixbuf_for_scalable_svg_app() {
        let dir = TestTempDir::new("svg_app");
        let svg_dir = dir.join("icons/hicolor/scalable/apps");
        std::fs::create_dir_all(&svg_dir).unwrap();
        let svg_path = svg_dir.join("org.example.ScalableApp.svg");
        std::fs::write(
            &svg_path,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><circle cx="16" cy="16" r="16" fill="purple"/></svg>"#,
        )
        .unwrap();

        let found = desktop::resolve_xdg_icon_in_dirs("org.example.ScalableApp", &[dir.to_path_buf()]);
        assert_eq!(found, Some(svg_path.clone()));

        let pb = pixbuf::load_file_pixbuf_fast(&svg_path, 32);
        assert!(pb.is_some(), "Pixbuf should successfully load SVG at 32x32");
        let square = pixbuf::normalize_pixbuf_to_size(pb.unwrap(), 32);
        assert_eq!(square.width(), 32);
        assert_eq!(square.height(), 32);
    }

    #[test]
    fn test_resolve_icon_pixbuf_unified_pipeline() {
        let dir = TestTempDir::new("ssot_test");
        let apps_dir = dir.join("icons/hicolor/scalable/apps");
        std::fs::create_dir_all(&apps_dir).unwrap();
        let svg_path = apps_dir.join("test.ssot.App.svg");
        std::fs::write(
            &svg_path,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect width="32" height="32" fill="yellow"/></svg>"#,
        )
        .unwrap();

        // 1. Direct path request
        let req_direct = IconRequest::Window {
            app_id: svg_path.to_str().unwrap(),
            pid: None,
        };
        let pb_direct = resolve_icon_pixbuf(&req_direct, 32);
        assert!(pb_direct.is_some(), "SSOT should resolve direct file path");

        // 2. Tray pixmap request
        let pixmaps = vec![RawIconPixmap {
            width: 16,
            height: 16,
            pixels: vec![255; 16 * 16 * 4],
        }];
        let req_tray = IconRequest::Tray {
            name: None,
            pixmap: Some(&pixmaps),
            theme_path: None,
            id: "tray-app",
        };
        let pb_tray = resolve_icon_pixbuf(&req_tray, 24);
        assert!(pb_tray.is_some(), "SSOT should resolve tray ARGB32 pixmaps");
    }

    #[test]
    fn test_resolve_via_desktop_and_xdg_skips_duplicate_xdg_lookup() {
        use std::cell::RefCell;

        // Case 1: find_desktop returns Some(safe_key) (fallback or same-name Icon=) -> resolve_xdg called ONCE.
        let calls_same = RefCell::new(Vec::<String>::new());
        let res = resolve_via_desktop_and_xdg(
            "org.example.SameName",
            |k| Some(k.to_string()),
            |k| {
                calls_same.borrow_mut().push(k.to_string());
                None::<PathBuf>
            },
            |_| Some(()),
        );
        assert!(res.is_none());
        assert_eq!(
            calls_same.borrow().as_slice(),
            &["org.example.SameName".to_string()],
            "Direct XDG lookup must not be repeated for the exact same icon key"
        );

        // Case 2: find_desktop returns a distinct icon name that fails -> direct XDG lookup tries safe_key.
        let calls_diff = RefCell::new(Vec::<String>::new());
        let res2 = resolve_via_desktop_and_xdg(
            "org.example.App",
            |_| Some("custom-desktop-icon".to_string()),
            |k| {
                calls_diff.borrow_mut().push(k.to_string());
                (k == "org.example.App").then(|| PathBuf::from("/tmp/app.png"))
            },
            |_| Some(()),
        );
        assert_eq!(res2, Some(()));
        assert_eq!(
            calls_diff.borrow().as_slice(),
            &["custom-desktop-icon".to_string(), "org.example.App".to_string()]
        );
    }

    #[test]
    fn test_resolve_icon_pixbuf_rejects_traversal_in_direct_paths() {
        let dir = TestTempDir::new("direct_traversal");
        let png = dir.join("icon.png");
        write_test_png(&png, 16, 16);
        let traversal = format!(
            "{}/../{}/icon.png",
            dir.display(),
            dir.file_name().unwrap().to_string_lossy()
        );
        assert!(resolve_icon_pixbuf(
            &IconRequest::Window {
                app_id: &traversal,
                pid: None
            },
            24
        )
        .is_none());
        assert!(resolve_icon_pixbuf(
            &IconRequest::Window {
                app_id: &traversal,
                pid: None
            },
            24
        )
        .is_none());
    }
}

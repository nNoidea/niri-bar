use gio::prelude::*;
use gtk::prelude::*;
use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::bar::BarWindow;
use crate::monitor::ReconcileCtx;

/// Live config/style error state. Config and style fail independently,
/// so each has its own slot — fixing one must not clear the other's badge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActiveError {
    pub config: Option<String>,
    pub style: Option<String>,
}

impl ActiveError {
    /// Badge text: config takes precedence when both are broken.
    pub fn message(&self) -> Option<&str> {
        self.config.as_deref().or(self.style.as_deref())
    }

    pub fn is_empty(&self) -> bool {
        self.config.is_none() && self.style.is_none()
    }
}

/// Pure filename filter for the hot-reload watcher: which watched file
/// (if any) does a `GFileMonitor` changed event refer to?
/// Checks both `file` and `other` so atomic renames (vim/helix write-tmp +
/// rename) are caught regardless of which side Gio reports.
pub fn watch_target_for_filenames(file_basename: Option<&str>, other_basename: Option<&str>) -> Option<&'static str> {
    for name in [file_basename, other_basename].into_iter().flatten() {
        if name == "config.toml" {
            return Some("config.toml");
        }
        if name == "style.css" {
            return Some("style.css");
        }
    }
    None
}

fn watch_target_for_event(file: &gio::File, other: Option<&gio::File>) -> Option<&'static str> {
    let file_base = file.basename();
    let other_base = other.and_then(|f| f.basename());
    watch_target_for_filenames(
        file_base.as_deref().and_then(|p| p.to_str()),
        other_base.as_deref().and_then(|p| p.to_str()),
    )
}

/// Re-apply the combined [`ActiveError`] to every bar: show the message
/// when any slot is set, clear only when both are `None`.
pub fn refresh_error_badges(bars: &Rc<RefCell<Vec<BarWindow>>>, err: &ActiveError) {
    let Ok(list) = bars.try_borrow() else { return };
    for b in list.iter() {
        match err.message() {
            Some(msg) => b.show_error(msg),
            None => b.clear_error(),
        }
    }
}

fn update_error_slot(ctx: &ReconcileCtx, is_style: bool, msg: Option<String>, refresh: bool) {
    if let Ok(mut err) = ctx.active_error.try_borrow_mut() {
        if is_style {
            err.style = msg;
        } else {
            err.config = msg;
        }
        if refresh {
            refresh_error_badges(&ctx.bars, &err);
        }
    }
}

/// Pure event filter for the hot-reload watcher: includes `Deleted` and
/// `MovedOut` so atomic editor saves go through the 100ms per-file debounce.
pub fn is_watched_file_event(event: gio::FileMonitorEvent) -> bool {
    use gio::FileMonitorEvent::*;
    matches!(
        event,
        Changed | Created | ChangesDoneHint | AttributeChanged | Moved | MovedIn | Renamed | Deleted | MovedOut
    )
}

fn apply_config_reload(
    ctx: &ReconcileCtx,
    sched: &Rc<dyn Fn()>,
    new_config: crate::config::AppConfig,
    warning: Option<String>,
) {
    let (Ok(mut cfg), Ok(mut mods), Ok(mut bars)) = (
        ctx.config.try_borrow_mut(),
        ctx.modules.try_borrow_mut(),
        ctx.bars.try_borrow_mut(),
    ) else {
        log_warn!("config", "Config reload contended; rescheduling");
        let next = ctx.clone();
        let next_sched = Rc::clone(sched);
        glib::idle_add_local_once(move || apply_config_reload(&next, &next_sched, new_config, warning));
        return;
    };

    *cfg = new_config.clone();
    mods.reload(&new_config);
    let old_bars: Vec<BarWindow> = bars.drain(..).collect();
    drop(bars);
    drop(mods);
    drop(cfg);

    crate::monitor::sync_tray_service(&ctx.tray_service, &new_config);
    update_error_slot(ctx, false, warning, false);

    if !old_bars.is_empty() {
        crate::niri::drag::cancel_and_cleanup_drag(&ctx.niri.drag, None);
        for b in &old_bars {
            b.window.set_visible(false);
        }
        glib::idle_add_local_once(move || {
            for b in old_bars {
                b.window.close();
            }
        });
    }
    sched();
}

/// Keeps the directory monitors alive; dropping it stops hot reloading.
pub struct FileWatcher {
    _dir: gio::FileMonitor,
    _links: Rc<RefCell<Vec<gio::FileMonitor>>>,
}

fn monitor_dir(dir: &Path) -> Option<gio::FileMonitor> {
    gio::File::for_path(dir)
        .monitor_directory(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
        .map_err(|e| log_warn!("hotreload", "Failed to start directory monitor on {dir:?}: {e}"))
        .ok()
}

/// Real paths of watched files that are symlinks out of `dir`, as dotfile managers create them.
/// Editing such a file raises no event in `dir` itself.
fn linked_files(dir: &Path) -> Vec<(PathBuf, &'static str)> {
    ["config.toml", "style.css"]
        .into_iter()
        .filter_map(|name| {
            let link = dir.join(name);
            let real = fs::canonicalize(&link).ok()?;
            (real != link).then_some((real, name))
        })
        .collect()
}

fn monitor_linked_files(dir: &Path, on_change: &Rc<dyn Fn(&'static str)>) -> Vec<gio::FileMonitor> {
    // Group linked files by parent directory so symlinking both config.toml and
    // style.css into the same dotfiles folder creates a single directory monitor.
    let mut by_parent: std::collections::HashMap<PathBuf, Vec<(PathBuf, &'static str)>> =
        std::collections::HashMap::new();
    for (real, name) in linked_files(dir) {
        if let Some(parent) = real.parent() {
            by_parent.entry(parent.to_path_buf()).or_default().push((real, name));
        }
    }

    by_parent
        .into_iter()
        .filter_map(|(parent, targets)| {
            let monitor = monitor_dir(&parent)?;
            let on_change = Rc::clone(on_change);
            monitor.connect_changed(move |_, file, other, event| {
                if !is_watched_file_event(event) {
                    return;
                }
                let matches_path = |f: &gio::File, expected: &Path| f.path().as_deref() == Some(expected);
                for (real, name) in &targets {
                    if matches_path(file, real) || other.is_some_and(|o| matches_path(o, real)) {
                        on_change(name);
                    }
                }
            });
            Some(monitor)
        })
        .collect()
}

/// Call `on_change` with the file name whenever `config.toml` or `style.css` in `config_dir`
/// changes, including through symlinks.
fn watch_config_files(config_dir: &Path, on_change: Rc<dyn Fn(&'static str)>) -> Option<FileWatcher> {
    let dir = fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
    let monitor = monitor_dir(&dir)?;
    let links = Rc::new(RefCell::new(monitor_linked_files(&dir, &on_change)));
    log_info!("hotreload", "Live config & style hot-reloading active on {dir:?}");

    let links_weak = Rc::downgrade(&links);
    monitor.connect_changed(move |_, file, other, event| {
        if !is_watched_file_event(event) {
            return;
        }
        let Some(name) = watch_target_for_event(file, other) else {
            return;
        };
        // The entry may now be a symlink to another file.
        if let Some(links) = links_weak.upgrade() {
            let fresh = monitor_linked_files(&dir, &on_change);
            links.replace(fresh);
        }
        on_change(name);
    });
    Some(FileWatcher {
        _dir: monitor,
        _links: links,
    })
}

pub fn setup_file_watcher(ctx: ReconcileCtx, schedule_reconcile: Rc<dyn Fn()>) -> Option<FileWatcher> {
    // Per-file debounce: a shared timer would drop one file when both are
    // saved within the same 100ms window (last event wins).
    let debounce_config: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
    let debounce_style: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));

    let on_change = move |target_name: &'static str| {
        let is_style = target_name == "style.css";

        let deb = Rc::clone(if is_style { &debounce_style } else { &debounce_config });
        let ctx = ctx.clone();
        let sched = Rc::clone(&schedule_reconcile);

        if let Some(src_id) = deb.borrow_mut().take() {
            src_id.remove();
        }

        let deb_clone = Rc::clone(&deb);
        let new_src = glib::timeout_add_local_once(std::time::Duration::from_millis(100), move || {
            *deb_clone.borrow_mut() = None;
            if is_style {
                match crate::style::reload_styles() {
                    Ok(()) => {
                        log_info!("style", "style.css live-reloaded successfully");
                        update_error_slot(&ctx, true, None, true);
                    }
                    Err(e) => {
                        log_warn!("style", "Live style reload error: {e}");
                        update_error_slot(&ctx, true, Some(e), true);
                    }
                }
            } else {
                match crate::config::reload_config_with_warnings() {
                    Ok((new_config, warnings)) => {
                        let warning = (!warnings.is_empty()).then(|| warnings.join("\n"));
                        if warning.is_some() {
                            log_warn!("config", "config.toml live-reloaded with warnings; updating layout");
                        } else {
                            log_info!("config", "config.toml live-reloaded successfully; updating layout");
                        }
                        apply_config_reload(&ctx, &sched, new_config, warning);
                    }
                    Err(e) => {
                        log_warn!("config", "Live config reload error: {e}");
                        update_error_slot(&ctx, false, Some(e), true);
                    }
                }
            }
        });
        *deb.borrow_mut() = Some(new_src);
    };

    watch_config_files(&crate::config::get_config_dir(), Rc::new(on_change))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_edits_behind_symlinked_config_are_noticed() {
        crate::util::run_gtk_test(|| {
            let tmp = crate::util::TestTempDir::new("hotreload-symlink");
            let (config_dir, dotfiles) = (tmp.join("niri-bar"), tmp.join("dotfiles"));
            fs::create_dir_all(&config_dir).unwrap();
            fs::create_dir_all(&dotfiles).unwrap();
            let (first, second) = (dotfiles.join("bar.toml"), dotfiles.join("bar2.toml"));
            fs::write(&first, "a").unwrap();
            fs::write(&second, "a").unwrap();
            let link = config_dir.join("config.toml");
            std::os::unix::fs::symlink(&first, &link).unwrap();

            let seen = Rc::new(RefCell::new(Vec::new()));
            let seen_cb = Rc::clone(&seen);
            let _watcher =
                watch_config_files(&config_dir, Rc::new(move |name| seen_cb.borrow_mut().push(name))).unwrap();
            let wait_for_change = |what: &str| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while seen.borrow().is_empty() {
                    assert!(std::time::Instant::now() < deadline, "{what} was not noticed");
                    glib::MainContext::default().iteration(false);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                assert!(seen.borrow().iter().all(|n| *n == "config.toml"));
            };

            fs::write(&first, "b").unwrap();
            wait_for_change("editing the linked file");

            // Pointing the link elsewhere must move the watch along with it.
            fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(&second, &link).unwrap();
            let settle = std::time::Instant::now() + std::time::Duration::from_millis(300);
            while std::time::Instant::now() < settle {
                glib::MainContext::default().iteration(false);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            seen.borrow_mut().clear();
            fs::write(&second, "b").unwrap();
            wait_for_change("editing the new link target");
        });
    }

    #[test]
    fn test_symlinks_into_same_dotfiles_dir_share_one_monitor() {
        crate::util::run_gtk_test(|| {
            let tmp = crate::util::TestTempDir::new("hotreload-shared-parent");
            let (config_dir, dotfiles) = (tmp.join("niri-bar"), tmp.join("dotfiles"));
            fs::create_dir_all(&config_dir).unwrap();
            fs::create_dir_all(&dotfiles).unwrap();
            let cfg_real = dotfiles.join("config.toml");
            let css_real = dotfiles.join("style.css");
            fs::write(&cfg_real, "a").unwrap();
            fs::write(&css_real, "b").unwrap();
            std::os::unix::fs::symlink(&cfg_real, config_dir.join("config.toml")).unwrap();
            std::os::unix::fs::symlink(&css_real, config_dir.join("style.css")).unwrap();

            let cb: Rc<dyn Fn(&'static str)> = Rc::new(|_| {});
            let monitors = monitor_linked_files(&config_dir, &cb);
            assert_eq!(
                monitors.len(),
                1,
                "config.toml and style.css in the same dotfiles folder must share one directory monitor"
            );
        });
    }

    #[test]
    fn test_watch_target_for_filenames() {
        // Direct hits on either side (covers atomic renames where Gio
        // reports the tmp name in `file` and the real name in `other`).
        assert_eq!(
            watch_target_for_filenames(Some("config.toml"), None),
            Some("config.toml")
        );
        assert_eq!(watch_target_for_filenames(Some("style.css"), None), Some("style.css"));
        assert_eq!(
            watch_target_for_filenames(Some("config.toml.tmp"), Some("config.toml")),
            Some("config.toml")
        );
        assert_eq!(
            watch_target_for_filenames(Some("goutputstream-XXXX"), Some("style.css")),
            Some("style.css")
        );
        // Unrelated files ignored.
        assert_eq!(watch_target_for_filenames(Some("other.txt"), None), None);
        assert_eq!(watch_target_for_filenames(None, None), None);
        assert_eq!(watch_target_for_filenames(Some("CONFIG.TOML"), None), None);
    }

    #[test]
    fn test_active_error_prefers_config_and_tracks_slots() {
        let mut err = ActiveError::default();
        assert!(err.is_empty());
        assert_eq!(err.message(), None);

        err.style = Some("css bad".into());
        assert!(!err.is_empty());
        assert_eq!(err.message(), Some("css bad"));

        // Config takes precedence but doesn't drop the style slot.
        err.config = Some("toml bad".into());
        assert_eq!(err.message(), Some("toml bad"));

        // Fixing style leaves config visible; fixing config reveals style.
        err.style = None;
        assert_eq!(err.message(), Some("toml bad"));
        err.config = None;
        assert!(err.is_empty());
    }

    #[test]
    fn test_is_watched_file_event_includes_delete_and_move_for_debounce() {
        use gio::FileMonitorEvent::*;
        for ev in [
            Changed,
            Created,
            ChangesDoneHint,
            AttributeChanged,
            Moved,
            MovedIn,
            Renamed,
            Deleted,
            MovedOut,
        ] {
            assert!(
                is_watched_file_event(ev),
                "{ev:?} must go through the debounced reload pipeline"
            );
        }
        assert!(!is_watched_file_event(PreUnmount));
        assert!(!is_watched_file_event(Unmounted));
    }
}

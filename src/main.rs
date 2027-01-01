#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::panic,
        clippy::expect_used,
        clippy::let_underscore_must_use
    )
)]

#[macro_use]
mod logger;
mod bar;
mod config;
mod dbus;
mod error_badge;
mod hotreload;
mod icon;
mod layer_shell;
mod modules;
mod monitor;
mod niri;
mod runtime;
mod style;
mod util;

use std::cell::RefCell;
use std::fs;
use std::rc::Rc;
use std::sync::Arc;

use glib::prelude::*;

use crate::bar::BarWindow;
use crate::config::load_config_with_error;
use crate::hotreload::{setup_file_watcher, ActiveError};
use crate::logger::init_logger;
use crate::modules::tray::TrayService;
use crate::monitor::{connect_monitor_and_sleep_signals, make_reconcile_scheduler, ReconcileCtx, ReconcileGate};
use crate::niri::NiriService;
use crate::style::init_styles;

const EMBEDDED_FONT: &[u8] = include_bytes!("../resources/NerdFont-Regular.ttf");

/// Handle CLI flags before GTK or logger init so `--help` and `--version` work headless.
/// Returns `Some(exit_code)` if a CLI flag was handled, or `None` to continue starting the bar.
fn cli_flags(args: &[String]) -> Option<i32> {
    match args.get(1)?.as_str() {
        "--version" | "-V" | "-v" => {
            println!("niri-bar v{}", env!("CARGO_PKG_VERSION"));
            Some(0)
        }
        "--help" | "-h" => {
            println!(
                "niri-bar v{}\n\nUSAGE:\n    niri-bar [OPTIONS]\n\nOPTIONS:\n    -h, --help       Print this help\n    -v, -V, --version Print version\n        --check      Validate config + CSS and exit (0 ok, 1 error)\n\nENV:\n    NIRI_SOCKET      Niri IPC socket (set by Niri)\n    NIRI_BAR_DEBUG=1 Verbose debug logs\n    RUST_LOG=debug   Verbose debug logs\n\nCONFIG:\n    ~/.config/niri-bar/config.toml (see resources/config.default.toml)\n    ~/.config/niri-bar/style.css",
                env!("CARGO_PKG_VERSION")
            );
            Some(0)
        }
        "--check" => {
            if run_check_cli() {
                Some(0)
            } else {
                Some(1)
            }
        }
        other => {
            eprintln!("niri-bar: unknown option '{other}' (see --help)");
            Some(2)
        }
    }
}

fn check_file_with(
    label: &str,
    path: &std::path::Path,
    missing_hint: &str,
    validate: impl FnOnce(&str) -> Result<(), String>,
) -> bool {
    if !path.exists() {
        println!("{label}: no file yet ({missing_hint})");
        return true;
    }
    match std::fs::read_to_string(path) {
        Ok(content) => match validate(&content) {
            Ok(()) => {
                println!("{label} OK: {path:?}");
                true
            }
            Err(e) => {
                eprintln!("{label} ERROR {path:?}: {e}");
                false
            }
        },
        Err(e) => {
            eprintln!("{label} READ ERROR {path:?}: {e}");
            false
        }
    }
}

fn check_config_and_css_in(dir: &std::path::Path) -> bool {
    // Same parser as startup/live-reload (per-section fallback +
    // validation), and treat any config warnings as validation errors.
    let cfg_ok = check_file_with("config", &dir.join("config.toml"), "defaults would be used", |s| {
        let (_cfg, warnings) = crate::config::reload_config_from_str_with_warnings(s)?;
        if warnings.is_empty() {
            Ok(())
        } else {
            Err(warnings.join("; "))
        }
    });
    let css_ok = check_file_with(
        "css",
        &dir.join("style.css"),
        "embedded default would be used",
        crate::style::validate_css,
    );
    cfg_ok && css_ok
}

fn run_check_cli() -> bool {
    #[cfg(not(test))]
    if !gtk::is_initialized() {
        crate::util::ensure_cairo_renderer();
        let _ = gtk::init();
    }
    check_config_and_css_in(&crate::config::get_config_dir())
}

/// Claim the session-bus instance name. Returns false when another niri-bar
/// already owns it — duplicate instances would stack duplicate bars,
/// duplicate fullscreen drag overlays, and split press/release event
/// delivery between two independent drag states (ghost on the wrong
/// monitor, stuck drags). No bus available (tests/headless) allows startup.
static SINGLE_INSTANCE_DBUS: std::sync::OnceLock<zbus::Connection> = std::sync::OnceLock::new();

fn ensure_single_instance() -> bool {
    const NAME: &str = "org.nnoidea.niri-bar";

    let res = crate::runtime::handle().block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let conn = zbus::connection::Builder::session().build().await?;
            match conn
                .request_name_with_flags(NAME, zbus::fdo::RequestNameFlags::DO_NOT_QUEUE)
                .await
            {
                Ok(_) => Ok(Some(conn)),
                Err(zbus::Error::NameTaken) => Ok(None),
                Err(e) => Err(e),
            }
        })
        .await
    });

    match res {
        Ok(Ok(Some(conn))) => {
            // Keep the connection alive for the entire process lifetime so D-Bus
            // does not release the name when this function returns.
            let _ = SINGLE_INSTANCE_DBUS.set(conn);
            true
        }
        Ok(Ok(None)) => {
            log_error!(
                "startup",
                "Another niri-bar instance already owns the session bus name; exiting to avoid duplicate bars and competing drag overlays."
            );
            eprintln!(
                "\x1b[1;31merror:\x1b[0m Another niri-bar instance is already running (owns org.nnoidea.niri-bar). Refusing to start a second one."
            );
            false
        }
        // Without a session bus the check cannot be made; a bar is better than none.
        Ok(Err(e)) => {
            log_warn!("startup", "Could not check for another running instance: {e}");
            true
        }
        Err(_) => {
            log_warn!(
                "startup",
                "Could not check for another running instance: session bus timed out"
            );
            true
        }
    }
}

fn register_embedded_font() {
    if let Some(data_dir) = crate::util::xdg_data_home() {
        let font_dir = data_dir.join("fonts/niri-bar");
        let font_path = font_dir.join("NerdFont-Regular.ttf");

        let needs_write = match fs::metadata(&font_path) {
            Ok(meta) => meta.len() as usize != EMBEDDED_FONT.len(),
            Err(_) => true,
        };

        if needs_write {
            if let Err(e) = fs::create_dir_all(&font_dir) {
                log_warn!("startup", "Failed to create font dir {font_dir:?}: {e}");
                return;
            }
            if let Err(e) = fs::write(&font_path, EMBEDDED_FONT) {
                log_warn!("startup", "Failed to write embedded font {font_path:?}: {e}");
                return;
            }
            crate::runtime::spawn(async move {
                let fc = crate::modules::resolve_helper("fc-cache");
                if let Err(e) = tokio::process::Command::new(&fc)
                    .arg("-f")
                    .arg(&font_dir)
                    .output()
                    .await
                {
                    // `fc-cache` failure is non-fatal; font still loads via fontconfig fallback.
                    log_warn!("startup", "fc-cache failed for {font_dir:?}: {e}");
                }
            });
        }
    }
}

fn spawn_shutdown_signal_handler(main_loop: &glib::MainLoop) {
    let (sig_tx, sig_rx) = async_channel::bounded::<&'static str>(1);
    crate::runtime::spawn(async move {
        use tokio::signal::unix::{signal, Signal, SignalKind};
        async fn recv_or_pending(sig: Option<Signal>) {
            match sig {
                Some(mut s) => {
                    s.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        }
        let sigint = signal(SignalKind::interrupt()).ok();
        let sigterm = signal(SignalKind::terminate()).ok();
        let sig_name = tokio::select! {
            _ = recv_or_pending(sigint) => "SIGINT (Ctrl+C)",
            _ = recv_or_pending(sigterm) => "SIGTERM (System shutdown / logout)",
        };
        let _ = sig_tx.send(sig_name).await;
    });
    let loop_quit = main_loop.clone();
    glib::MainContext::default().spawn_local(async move {
        if let Ok(sig_name) = sig_rx.recv().await {
            log_info!("lifecycle", "Received {sig_name}. Shutting down niri-bar cleanly...");
            loop_quit.quit();
        }
    });
}

fn spawn_niri_update_loop(
    bars: &Rc<RefCell<Vec<BarWindow>>>,
    niri: &Arc<NiriService>,
    config: &Rc<RefCell<crate::config::AppConfig>>,
    schedule_reconcile: &Rc<dyn Fn()>,
) {
    let bars_update = Rc::clone(bars);
    let niri_update = Arc::clone(niri);
    let config_update = Rc::clone(config);
    let sched_niri = Rc::clone(schedule_reconcile);
    let update_rx = niri.update_rx.clone();

    glib::MainContext::default().spawn_local(async move {
        while update_rx.recv().await.is_ok() {
            while update_rx.try_recv().is_ok() {}
            if niri_update.drag.should_cleanup_cancel() {
                crate::niri::drag::reset_all_cursors_and_overlay(None);
            }
            match bars_update.try_borrow_mut() {
                Ok(mut list) => {
                    let cfg = config_update.borrow();
                    for bar in list.iter_mut() {
                        bar.update(&niri_update, &cfg);
                    }
                }
                Err(e) => {
                    log_warn!("monitor", "Bar update contended ({e}); scheduling reconcile");
                    sched_niri();
                }
            }
        }
    });
}

fn main() {
    let argv: Vec<String> = std::env::args().collect();
    if let Some(code) = cli_flags(&argv) {
        // disgusting, but its for CLI compliance
        std::process::exit(code);
    }
    crate::util::ensure_optimal_process_env(&argv);

    init_logger();
    if !ensure_single_instance() {
        std::process::exit(1);
    }
    register_embedded_font();
    crate::icon::preload_desktop_entries_async();

    log_info!(
        "startup",
        "Starting niri-bar v{} (PID: {}, NIRI_SOCKET: {:?})",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        std::env::var("NIRI_SOCKET").ok()
    );

    if gtk::init().is_err() {
        log_error!("startup", "Failed to initialize GTK.");
        eprintln!(
            "\x1b[1;31merror:\x1b[0m Failed to initialize GTK. Ensure a Wayland display is available (Niri session)."
        );
        std::process::exit(1);
    }

    if !layer_shell::is_available() {
        let err_msg = layer_shell::missing_library_error_message();
        log_error!("startup", "{}", err_msg);
        eprintln!("\x1b[1;31merror:\x1b[0m {}", err_msg);
        std::process::exit(1);
    }

    if let Some(settings) = gtk::Settings::default() {
        settings.set_property("gtk-application-prefer-dark-theme", true);
    }

    let (config_val, initial_config_err) = load_config_with_error();
    let config = Rc::new(RefCell::new(config_val));
    let initial_style_err = init_styles();

    let niri = Arc::new(NiriService::new());
    let tray_service = Rc::new(RefCell::new(
        config
            .borrow()
            .modules
            .contains_module("tray")
            .then(|| Arc::new(TrayService::new())),
    ));
    let modules = Rc::new(RefCell::new(crate::modules::SharedModules::new(&config.borrow())));
    let bars: Rc<RefCell<Vec<BarWindow>>> = Rc::new(RefCell::new(Vec::new()));
    let initial_err = ActiveError {
        config: initial_config_err,
        style: initial_style_err,
    };
    let active_error: Rc<RefCell<ActiveError>> = Rc::new(RefCell::new(initial_err));
    // Kept alive for the process lifetime: dropping the monitor stops events.
    let mut _file_monitor = None;

    let main_loop = glib::MainLoop::new(None, false);
    spawn_shutdown_signal_handler(&main_loop);

    let Some(display) = gdk::Display::default() else {
        log_error!("startup", "No default GDK display available; exiting.");
        eprintln!("\x1b[1;31merror:\x1b[0m No Wayland/GDK display available.");
        std::process::exit(1);
    };

    let ctx = ReconcileCtx {
        display: display.clone(),
        bars: Rc::clone(&bars),
        config: Rc::clone(&config),
        niri: Arc::clone(&niri),
        tray_service: Rc::clone(&tray_service),
        modules: Rc::clone(&modules),
        gate: ReconcileGate::default(),
        active_error: Rc::clone(&active_error),
    };

    let schedule_reconcile = make_reconcile_scheduler(&ctx);
    schedule_reconcile();
    _file_monitor = setup_file_watcher(ctx, Rc::clone(&schedule_reconcile));
    connect_monitor_and_sleep_signals(&display, &niri, &schedule_reconcile);
    spawn_niri_update_loop(&bars, &niri, &config, &schedule_reconcile);

    main_loop.run();

    log_info!(
        "lifecycle",
        "niri-bar event loop ended. Process exiting cleanly (PID: {}).",
        std::process::id()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_cli_flags() {
        assert_eq!(cli_flags(&args(&["niri-bar"])), None);
        assert_eq!(cli_flags(&args(&["niri-bar", "--version"])), Some(0));
        assert_eq!(cli_flags(&args(&["niri-bar", "-V"])), Some(0));
        assert_eq!(cli_flags(&args(&["niri-bar", "-v"])), Some(0));
        assert_eq!(cli_flags(&args(&["niri-bar", "--help"])), Some(0));
        assert!(cli_flags(&args(&["niri-bar", "--check"])).is_some());
        assert_eq!(
            cli_flags(&args(&["niri-bar", "--chekc"])),
            Some(2),
            "a mistyped flag must not start a second bar"
        );
    }

    /// Another owner on the session bus → refuse. Holds the name on a
    /// throwaway connection so `ensure_single_instance` (separate shared
    /// connection) sees it as taken; if a live bar owns it instead, that
    /// proves refusal directly. Skips only when the bus itself is broken.
    #[test]
    fn test_single_instance_refuses_when_owned() {
        let owned = crate::runtime::handle().block_on(async {
            let Ok(conn) = zbus::connection::Builder::session().build().await else {
                return None;
            };
            match conn
                .request_name_with_flags("org.nnoidea.niri-bar", zbus::fdo::RequestNameFlags::DO_NOT_QUEUE)
                .await
            {
                // We own it, or a live bar does: either way refusal must trigger.
                Ok(_) | Err(zbus::Error::NameTaken) => Some(conn),
                Err(_) => None,
            }
        });
        if let Some(_conn) = owned {
            assert!(!ensure_single_instance());
        }
    }

    #[test]
    fn test_check_config_and_css_in_isolated_dir() {
        crate::util::run_gtk_test(|| {
            let tmp = crate::util::TestTempDir::new("check_cli");

            // Missing files fall back to embedded defaults -> valid
            assert!(check_config_and_css_in(&tmp));

            // Valid config + CSS
            std::fs::write(tmp.join("config.toml"), "position = \"left\"\nsize = 48\n").expect("write cfg");
            std::fs::write(tmp.join("style.css"), "button { color: #ffffff; }\n").expect("write css");
            assert!(check_config_and_css_in(&tmp));

            // Broken TOML -> fails check
            std::fs::write(tmp.join("config.toml"), "position = [unclosed\n").expect("write bad cfg");
            assert!(!check_config_and_css_in(&tmp));

            // Restore valid TOML, break CSS -> fails check
            std::fs::write(tmp.join("config.toml"), "position = \"left\"\n").expect("write cfg");
            std::fs::write(tmp.join("style.css"), "button { color: red;\n").expect("write bad css");
            assert!(!check_config_and_css_in(&tmp));

            // Balanced braces with invalid GTK CSS property -> fails check when GTK is active
            std::fs::write(tmp.join("style.css"), "button { unknown-gtk-property: 123px; }\n")
                .expect("write bad gtk css");
            assert!(!check_config_and_css_in(&tmp));

            // Restore valid CSS, test config warnings fail --check
            std::fs::write(tmp.join("style.css"), "button { color: #ffffff; }\n").expect("write css");
            for bad_cfg in [
                "positon = \"left\"\n",
                "position = \"centre\"\n",
                "[clock]\nformat_vertical = \"%Q\"\n",
                "[modules]\nend = [\"clok\"]\n",
                "spacing = -1\n",
            ] {
                std::fs::write(tmp.join("config.toml"), bad_cfg).expect("write warning cfg");
                assert!(
                    !check_config_and_css_in(&tmp),
                    "expected --check to fail on config warning: {bad_cfg}"
                );
            }
        });
    }
}

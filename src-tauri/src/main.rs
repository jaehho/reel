// No extra console window on Windows in release; harmless elsewhere.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod clip_server;
mod commands;

/// Stop the webview from zooming the whole UI on a touchpad pinch, and hand the
/// gesture to the front end so it can scale the clip on the stage instead.
///
/// On Linux a pinch never reaches the DOM: GDK delivers it as a `GDK_TOUCHPAD_PINCH`
/// event and WebKitGTK claims it with a `GtkGestureZoom` of its own (it imports
/// `gtk_gesture_zoom_new` — check with `nm -D -u` on libwebkit2gtk). So there's no
/// `wheel` event to `preventDefault`, and watching the WebView's `zoom-level`
/// property doesn't help either: WebKit scales the page internally without ever
/// going through the GObject setter, so `notify::zoom-level` stays silent.
///
/// So the gesture has to be intercepted at the GTK layer, and it takes two pieces:
///   1. A capture-phase `GestureZoom` of our own turns the raw pinch into a scale
///      factor we can forward to the UI. Capture runs before the target widget's
///      own controllers, so we see it first.
///   2. That is *not* enough to stop WebKit — a claimed capture-phase gesture was
///      observed still letting the event through to the `event` signal. So the
///      `event` handler returns `Stop`, which halts the RUN_LAST emission before
///      the class closure where WebKit does its zooming.
///
/// `zoom-level` is still pinned as a backstop, for ctrl+= and anything else that
/// drives the property directly.
///
/// Set `REEL_ZOOM_DEBUG=1` to log what GDK actually delivers here — the one thing
/// that can't be checked without a touchpad.
#[cfg(target_os = "linux")]
fn pin_page_zoom(app: &tauri::App) {
    use gtk::prelude::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use tauri::{Emitter, Manager};
    use webkit2gtk::WebViewExt;

    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let handle = window.clone();
    let _ = window.with_webview(move |wv| {
        let view = wv.inner();
        let debug = std::env::var_os("REEL_ZOOM_DEBUG").is_some();

        // GtkGesture only sees touchpad gestures if the window asks for them, and
        // we can't assume WebKit's mask is ours to inherit.
        view.add_events(gtk::gdk::EventMask::TOUCHPAD_GESTURE_MASK);

        // Claiming the gesture in the capture phase turned out NOT to stop
        // propagation — the debug build showed every pinch still arriving here, at
        // the `event` signal, which runs after capture. So this is where it dies.
        // A handler connected with g_signal_connect runs before the class closure
        // on a RUN_LAST signal, and returning Stop halts emission, so WebKit's own
        // handling never runs. The capture gesture above still sees the event first
        // and does the useful work (turning it into a scale factor).
        view.connect_event(move |_, ev| {
            let kind = ev.event_type();
            if debug && matches!(kind, gtk::gdk::EventType::TouchpadPinch) {
                eprintln!("reel: swallowing gdk {kind:?}");
            }
            if kind == gtk::gdk::EventType::TouchpadPinch {
                gtk::glib::Propagation::Stop
            } else {
                gtk::glib::Propagation::Proceed
            }
        });

        // `scale-changed` reports scale relative to the start of the gesture, but
        // the UI multiplies its own scale by what we send — so send the step since
        // the last callback, and reset the reference on each new gesture.
        let last = Rc::new(Cell::new(1.0_f64));
        let zoom = gtk::GestureZoom::builder()
            .widget(&view)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        {
            let last = last.clone();
            zoom.connect_begin(move |_, _| last.set(1.0));
        }
        {
            let last = last.clone();
            let handle = handle.clone();
            zoom.connect_scale_changed(move |_, scale| {
                let prev = last.get();
                if !(scale.is_finite() && scale > 0.0 && prev > 0.0) {
                    return;
                }
                last.set(scale);
                if debug {
                    eprintln!("reel: pinch scale {scale:.3} step {:.3}", scale / prev);
                }
                let _ = handle.emit("pinch-zoom", scale / prev);
            });
        }
        // GTK3 widgets hold only a weak pointer to their controllers, so dropping
        // this handle would quietly unhook the gesture. It lives as long as the app.
        std::mem::forget(zoom);

        // Backstop: anything that moves the property itself gets snapped back.
        // Setting it re-enters this handler once with 1.0, which returns — no loop.
        view.connect_zoom_level_notify(move |view| {
            let z = view.zoom_level();
            if (z - 1.0).abs() < 1e-6 {
                return;
            }
            if debug {
                eprintln!("reel: zoom-level moved to {z:.3}, pinning back to 1");
            }
            view.set_zoom_level(1.0);
            let _ = handle.emit("pinch-zoom", z);
        });
    });
}

/// Give the screen a resolution when its GDK backend left it unset. Broadway,
/// the backend `scripts/dev` puts the window on, never sets one (Wayland does,
/// and X11 does from XSETTINGS or `Xft.dpi`), and WebKitGTK scales the page by
/// the screen's DPI over 96: an unset -1 makes `devicePixelRatio` -1/96 and lays
/// the page out with no width. WebKit reads it when Tauri makes the window, before the setup hook, so
/// this starts GTK itself; tao's own `gtk::init` then finds it started.
#[cfg(target_os = "linux")]
fn default_unset_screen_dpi() {
    /// CSS's inch is 96 px, so this DPI leaves the page at its own scale.
    const CSS_DPI: f64 = 96.0;
    if gtk::init().is_err() {
        return;
    }
    if let Some(screen) = gtk::gdk::Screen::default() {
        if screen.resolution() < 0.0 {
            screen.set_resolution(CSS_DPI);
        }
    }
}

fn main() {
    // Before anything that might fail: stderr dies with the terminal, and most of
    // reel's work happens on background threads whose panics nobody ever sees.
    let cfg = reel_core::Config::from_env();
    reel_core::log::init(&cfg);
    #[cfg(target_os = "linux")]
    log_ways_out();
    reel_core::log::event(
        reel_core::log::Level::Info,
        "tauri",
        "reel started",
        Some(serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "lib": cfg.lib.display().to_string(),
        })),
    );

    // Stream library clips to the <video> player over a loopback HTTP server:
    // WebKitGTK's media backend can't load a custom URI scheme (WebKit bug
    // 146351), but it plays http://127.0.0.1 with range/seek. serve_clip
    // scope-guards every path to the library.
    let clip_base = clip_server::start().expect("failed to start clip server");
    eprintln!("reel: serving clips on {clip_base}");
    reel_core::log::info("tauri", &format!("clip server on {clip_base}"));

    #[cfg(target_os = "linux")]
    default_unset_screen_dpi();

    tauri::Builder::default()
        .setup(|_app| {
            #[cfg(target_os = "linux")]
            pin_page_zoom(_app);
            #[cfg(target_os = "linux")]
            quit_on_signals(_app.handle());
            Ok(())
        })
        .manage(commands::ClipBase(clip_base))
        .invoke_handler(tauri::generate_handler![
            commands::clip_base,
            commands::list_trips,
            commands::scan_card,
            commands::thumb,
            commands::import_session,
            commands::share_trip,
            commands::plan_reclaim,
            commands::commit_reclaim,
            commands::recopy_from_card,
            commands::plan_archive,
            commands::commit_archive,
            commands::review_playlist,
            commands::save_marks,
            commands::save_review_state,
            commands::card_playlist,
            commands::make_proxy,
            commands::make_card_proxy,
            commands::cut_trip,
            commands::grab_still,
            commands::open_in_editor,
            commands::reveal_path,
            commands::clip_health,
            commands::move_clips,
            commands::rename_trip,
            commands::merge_trips,
            commands::delete_clips,
            commands::delete_trip_preview,
            commands::delete_trip,
            commands::clear_discarded,
            commands::cloud_contributors,
            commands::pull_person,
            commands::sync_status,
            commands::cloud_clips,
            commands::sync_trip,
            commands::sync_all,
            commands::sync_plan,
            commands::job_stop,
            commands::dedup_scan,
            commands::dedup_resolve,
            commands::sharing_status,
            commands::trip_shares,
            commands::share_add,
            commands::share_remove,
            commands::share_friends,
            commands::sharee_search,
            commands::log_event,
            commands::log_path,
        ])
        .build(tauri::generate_context!())
        .expect("error while running reel")
        .run(|_, event| {
            if let tauri::RunEvent::Exit = event {
                log_exit("reel exiting");
            }
        });
}

/// Whether reel's way out has been logged: Tauri's own exit ends in `exit()`
/// too, which [`log_exit_outside_tauri`] would otherwise log again.
static EXIT_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Log reel's way out, once, so a reel found gone says why (#97).
fn log_exit(msg: &str) {
    if !EXIT_LOGGED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        reel_core::log::info("tauri", msg);
    }
}

/// Log the end of a reel that a library ended by calling `exit()` outside
/// Tauri, as GTK does when it loses a Broadway or X display.
#[cfg(target_os = "linux")]
extern "C" fn log_exit_outside_tauri() {
    log_exit("reel exiting: exit() called outside its event loop");
}

/// Log how reel ends where Tauri doesn't see it (#97): a library's `exit()`,
/// and GDK's message on losing the Wayland compositor, after which GDK ends the
/// process with `_exit`, which nothing else sees. A start with no line about
/// its end was a kill nothing catches (SIGKILL, the OOM killer) or a crash.
#[cfg(target_os = "linux")]
fn log_ways_out() {
    // SAFETY: registers a plain function; it is never unregistered.
    unsafe { libc::atexit(log_exit_outside_tauri) };
    log_gdk_messages();
}

/// Log a quit asked for by a signal, then quit.
#[cfg(target_os = "linux")]
fn quit_on_signals(app: &tauri::AppHandle) {
    for (signum, name) in [
        (libc::SIGTERM, "SIGTERM"),
        (libc::SIGHUP, "SIGHUP"),
        (libc::SIGINT, "SIGINT"),
    ] {
        // One ignored when reel started (`nohup`) stays ignored, as in a shell.
        if signal_ignored(signum) {
            continue;
        }
        let app = app.clone();
        gtk::glib::unix_signal_add(signum, move || {
            reel_core::log::info("tauri", &format!("reel got {name}; quitting"));
            app.exit(0);
            // Removing the source would give the signal back its default, so
            // a second one during the quit would kill reel without a trace.
            gtk::glib::ControlFlow::Continue
        });
    }
}

#[cfg(target_os = "linux")]
fn signal_ignored(signum: i32) -> bool {
    // SAFETY: a zeroed sigaction is a valid out-parameter, and a null new
    // action only reads the current one.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signum, std::ptr::null(), &mut current) == 0
            && current.sa_sigaction == libc::SIG_IGN
    }
}

/// Copy GDK's messages into reel's log, then write each message as GLib
/// always does. GLib allows one writer per process, set by the program.
#[cfg(target_os = "linux")]
fn log_gdk_messages() {
    use gtk::glib::{self, LogLevel};
    glib::log_set_writer_func(|level, fields| {
        let field = |key: &str| {
            fields
                .iter()
                .find(|f| f.key() == key)
                .and_then(|f| f.value_str())
        };
        let shown = !matches!(level, LogLevel::Info | LogLevel::Debug);
        if let (true, Some("Gdk"), Some(msg)) = (shown, field("GLIB_DOMAIN"), field("MESSAGE")) {
            reel_core::log::warn("gdk", msg);
        }
        glib::log_writer_default(level, fields)
    });
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    /// GDK's last word before it ends reel with `_exit` on losing the Wayland
    /// compositor reaches reel's log (#97); other libraries' messages don't.
    #[test]
    fn gdks_message_on_losing_the_compositor_is_logged() {
        let d = tempfile::tempdir().unwrap();
        reel_core::log::init_at(d.path().to_path_buf());
        super::log_gdk_messages();
        gtk::glib::g_message!("Gdk", "Lost connection to Wayland compositor.");
        gtk::glib::g_warning!(
            "atspi",
            "AT-SPI: Error retrieving accessibility bus address"
        );
        let log = std::fs::read_to_string(d.path().join("reel.jsonl")).unwrap();
        assert!(
            log.contains("Lost connection to Wayland compositor."),
            "{log}"
        );
        assert!(!log.contains("AT-SPI"), "{log}");
    }
}

//! River for the desktop.
//!
//! `cargo run -p river-desktop` opens the window. Headless, `-- --snap out.png --scene NAME`
//! renders a screen without touching the network (`-- --list-scenes` names them).
//! `-- --help` / `-h` prints usage and exits. `-- --version` / `-V` prints the app's version.
//! `-- --node host:port` (or `FREENET_NODE=host:port`) uses a Freenet node somewhere else instead
//! of the one on this computer. `-- --node-check` prints the node the arguments and environment
//! name and exits (2 if the address is not valid).
//! `-- --self-update` checks for, installs and starts a newer signed River once, without a
//! window (see `update/`). On Windows, `-- --cpu-render` draws on the CPU for one run (see
//! `cpu_render`). `-- --background` starts hidden in the tray (what start at login
//! runs). Where nothing reads stderr (a Windows release build, a launcher with no output) the
//! app's stderr goes to a log file instead (see `log`).
//!
//! Only one River runs per user: a second launch shows the first one's window and exits.
// Test code stamps arbitrary times; the rule is for what production signs (freenet/river#971).
#![cfg_attr(test, allow(clippy::disallowed_methods))]
// No console window behind the app on Windows release builds.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app_icon;
mod autostart;
mod background;
#[cfg(all(unix, not(target_os = "macos")))]
mod compositor;
#[cfg(windows)]
mod console;
mod cpu_render;
mod diagnostics;
mod host;
#[cfg(all(unix, not(target_os = "macos")))]
mod hyprland;
mod install;
#[cfg(all(unix, not(target_os = "macos")))]
mod keep_floating;
/// Windows and macOS hide a window without destroying it, so it comes back as it was.
#[cfg(any(windows, target_os = "macos"))]
mod keep_floating {
    pub(crate) fn before_hide() {}
    pub(crate) fn after_show() {}
}
mod log;
mod notify;
mod release;
mod single;
#[cfg(all(unix, not(target_os = "macos")))]
mod sway;
mod system_info;
mod tray;
mod update;
mod window_place;
mod winstall;
#[cfg(all(unix, not(target_os = "macos")))]
mod x11_check;

use std::io::IsTerminal;
use std::sync::Arc;

use river_app::address::NodeChoice;
use river_app::{Controller, NodeHost, RiverApp};

fn main() {
    // Before any window, which takes its title-bar icon when it is made (Windows).
    app_icon::set();
    // Before the window connects: libwayland removes `WAYLAND_SOCKET` once it uses it.
    #[cfg(all(unix, not(target_os = "macos")))]
    compositor::note_start_env();
    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        // Not println!, which panics when stdout is a closed pipe.
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), "river {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if wants_help(std::env::args_os()) {
        use std::io::Write;
        let _ = write!(
            std::io::stdout(),
            "River desktop client ({})\n\n\
             Usage: river [OPTIONS]\n\n\
             Options:\n  \
               -h, --help           Print this help message and exit\n  \
               -V, --version        Print version information and exit\n  \
               --node <host:port>   Connect to a specific Freenet node (or set FREENET_NODE)\n  \
               --background         Start minimized in the background\n  \
               --cpu-render         Force software rendering (Windows only)\n  \
               --node-check         Print the resolved Freenet node address and exit\n  \
               --update-status      Print auto-update status and exit\n  \
               --self-update        Check for and apply an update, then exit\n",
            env!("CARGO_PKG_VERSION")
        );
        return;
    }
    // The OS build and graphics adapters, printed by a child process the app starts for its
    // diagnostics (system_info.rs), so a driver crash while probing never takes the app down.
    if matches!(std::env::args().nth(1).as_deref(), Some(system_info::FLAG)) {
        system_info::print();
        return;
    }
    if matches!(
        std::env::args().nth(1).as_deref(),
        Some(cpu_render::PROBE_FLAG)
    ) {
        cpu_render::print_probe();
        return;
    }
    // `--uninstall`: remove River's install (Windows).
    #[cfg(windows)]
    if let Some(code) = winstall::uninstall_command() {
        std::process::exit(code);
    }
    if std::env::args_os().any(|a| a == "--node-check") {
        node_check();
    }
    if matches!(std::env::args().nth(1).as_deref(), Some("--update-status")) {
        std::process::exit(update::host::print_status());
    }
    if matches!(std::env::args().nth(1).as_deref(), Some("--self-update")) {
        std::process::exit(update::host::run_cli());
    }
    // A headless run (`--snap`, `--tree`, `--script`, ...) gets a window with nothing behind
    // it, so rendering a screen never probes for a node or installs anything. Use
    // `river_app::headless_app` so `.on_popup_menu` and blur dismissal stay wired in scripts
    // without triggering `focus_changed` read-marking during snapshot runs.
    if rune::is_headless() {
        river_app::headless_app().run();
        return;
    }
    // A Windows river.exe started from outside its install folder offers to install itself
    // (see `winstall`) instead of starting.
    #[cfg(windows)]
    if winstall::maybe_offer() {
        return;
    }
    #[cfg(windows)]
    notify::register_identity();
    let host = Arc::new(host::DesktopHost::new());
    // The node to use: `--node host:port`, else $FREENET_NODE, else the address saved from the
    // app's own screens, else the Freenet on this computer.
    let startup = NodeChoice::startup(std::env::args_os(), host.config_dir().as_deref());
    // Lines for stderr that come before the log is open (it is opened only by a River that is
    // going to stay: a second launch must not rotate the first one's file).
    let mut early: Vec<String> = Vec::new();
    if let Some(problem) = &startup.problem {
        // From a terminal this is a command that failed. Anywhere else (a launcher, a Windows
        // release build with no console) nobody would see it, so the window says it.
        if std::io::stderr().is_terminal() {
            say(problem);
            std::process::exit(2);
        }
        early.push(problem.to_string());
    }
    if let Some(notice) = &startup.notice {
        early.push(notice.to_string());
    }
    let updater = update::host::DesktopUpdate::new();
    let background_start = std::env::args_os().any(|a| a == autostart::BACKGROUND_FLAG);
    let settings = Arc::new(background::DesktopBackground::new(host.config_dir()));
    // One River per user: a later launch shows this one's window and leaves. This comes before
    // the updater counts the start (`on_start`), so a launch that only shows the first River
    // is not counted as an unconfirmed start of a swapped-in version.
    let instance = host.config_dir().and_then(|dir| {
        let token = std::env::var("XDG_ACTIVATION_TOKEN")
            .or_else(|_| std::env::var("DESKTOP_STARTUP_ID"))
            .ok();
        match single::acquire(&dir, token.as_deref()) {
            Ok(single::Start::First(guard)) => {
                let guard = Arc::new(guard);
                single::register(&guard);
                // The installed copy keeps Apps & features' version current (winstall).
                #[cfg(windows)]
                winstall::refresh_registration();
                Some(guard)
            }
            Ok(single::Start::Running { asked }) => {
                // An updater waiting on this launch is released: leaving at once would read as
                // a failed start. Only when the running River was reached.
                if asked && let Some(u) = &updater {
                    u.second_launch_here();
                }
                for line in &early {
                    say(line);
                }
                if !asked {
                    tell_user(
                        "River is already running but did not answer. Look for its icon \
                         in the tray, or quit it and start it again.",
                    );
                }
                std::process::exit(0);
            }
            // Better two Rivers than none.
            Err(e) => {
                early.push(format!("couldn't check for another River: {e}"));
                None
            }
        }
    });
    // Only the River that stays decides how to draw: a launch that just shows the first one
    // has left above without probing. This is after the lock is taken and before Rune starts
    // (it picks its renderer when the window opens), and before this River answers a second
    // launch (`serve`, below), whose wait covers the probe (`single::TRIES`). Draws on the CPU
    // when the setting, `--cpu-render` or the only adapter being a software one says so.
    early.extend(cpu_render::apply_at_startup(host.config_dir().as_deref()));
    // Diagnostics go to a file when nobody is reading stderr (see `log`).
    river_app::diag::on_failure(log::on_write_failure);
    let log_state = log::start(host.config_dir().as_deref());
    for line in &early {
        river_app::diag!("river: {line}");
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if let Err(problem) = x11_check::check() {
        drop(instance);
        tell_user(&problem);
        std::process::exit(1);
    }
    let for_app = updater.clone();
    let for_settings = settings.clone();
    // Whether the start has no window (decided below, before `init` runs).
    let windowless = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let windowless_in = windowless.clone();
    let badge = notify::Badge::default();
    let badge_in = badge.clone();
    let app = river_app::app(move |handle| {
        // The tray icon is made here on Windows and macOS: init runs on the thread that handles
        // the window system's events, which they need. A failure leaves the window up.
        #[cfg(any(windows, target_os = "macos"))]
        if !tray::start(&handle) {
            handle.open();
        }
        // The OS build and graphics adapters for "Copy diagnostics", gathered once Rune has made
        // its own GPU (see system_info for why the wait matters).
        system_info::spawn_after(update::CONFIRM_AFTER);
        // An updater waiting on this process (and probation after a swap) hears that this
        // version works once it has connected to the node (the app reports that itself) or,
        // failing that, after it has run for a while with its event loop turning.
        let updates = for_app.map(|u| {
            let (confirm, window) = (u.clone(), handle.clone());
            std::thread::spawn(move || {
                std::thread::sleep(update::CONFIRM_AFTER);
                window.update(move |_, _| river_app::UpdateHost::confirm_started(&*confirm));
            });
            let report = handle.clone();
            river_app::UpdateController::new(u, true, move |event| {
                report.update(move |s, _| s.apply_update(event))
            })
        });
        let notifier = notify::DesktopNotifier::new(handle.clone(), badge_in.clone());
        let rooms = handle.clone();
        let node = startup.choice.clone();
        let link = river_app::rooms::Link::for_node(
            &node.address.authority(),
            node.is_existing_node(),
            host.config_dir(),
            move |update, generation| {
                rooms.update(move |s, tx| s.apply_rooms_from(update, generation, tx))
            },
        );
        // Atlas's room index for Discover rooms, read only when the dialog opens, through the
        // node the rooms link uses.
        let discover_report = handle.clone();
        let discover = river_app::discover::Reader::for_link(link.clone(), move |view| {
            discover_report.update(move |s, _| s.chat.discover.set_index(view))
        });
        // The messages seen are saved on the node, for the Message history dialog.
        let history_report = handle.clone();
        let history = river_app::rooms::history::History::start(move |page| {
            history_report.update(move |s, tx| s.chat.message_history_page(page, tx))
        });
        link.keep_history(history.clone());
        let inbox_dir = host.config_dir();
        let app = RiverApp::attached_at_startup(
            Controller::new(host, handle).with_node(node),
            link,
            startup,
        )
        .with_notifier(Box::new(notifier))
        .with_inbox_in(inbox_dir)
        .with_background(for_settings)
        .with_history(Box::new(history))
        .with_window_shown(!windowless_in.load(std::sync::atomic::Ordering::Acquire));
        let app = app.with_log(Arc::new(diagnostics::DesktopLog::new(log_state)));
        let app = match discover {
            Some(reader) => app.with_discover(Box::new(reader)),
            None => app,
        };
        match updates {
            Some(updates) => app.with_updates(updates),
            None => app,
        }
    });
    let handle = app.handle();
    // Listening starts before anything slow, so a second launch is answered at once.
    if let Some(guard) = &instance {
        let show = handle.clone();
        let served = guard.serve(move |activation| {
            tray::open_serialized(&show, activation);
        });
        if let Err(e) = served {
            say(&format!("couldn't listen for a second River: {e}"));
        }
    }
    // After the command line has been accepted and the instance check passed: a start that
    // exits on a bad option, or only shows the other River, is not a failed update, so it is
    // not counted (see `Updater::on_start`).
    if let Some(u) = &updater {
        u.on_start();
    }
    // Only where this process already owns a console (debug or console builds; a release GUI
    // build never attaches to its parent's): Ctrl+C there quits River cleanly.
    #[cfg(windows)]
    console::quit_on_console_signals(handle.clone());
    let on_exit = updater.clone();
    let started = std::time::Instant::now();
    settings.refresh_login();
    // Linux has no event-loop thread to respect, and whether the desktop has a tray decides how
    // the app starts, so ask now.
    #[cfg(all(unix, not(target_os = "macos")))]
    let tray_expected = tray::start(&handle);
    #[cfg(any(windows, target_os = "macos"))]
    let tray_expected = true;
    // Closing the window hides it; `on_close` quits when there is no tray or the person asked
    // for closing to quit. Started at login, there is no window until the tray asks for one.
    let mut app = app
        .keep_running()
        .on_close_request(background::on_close_request)
        .on_close(background::on_close)
        .on_window(move |window| {
            badge.attach(window);
            window_place::attach(window);
        })
        .on_quit(|s, _| {
            window_place::save_now();
            s.save_inbox();
            // Before Rune destroys its windows: the icon's message window is one of them, and
            // removing the icon needs it alive. `fast_exit` below is the backstop.
            #[cfg(any(windows, target_os = "macos"))]
            tray::stop();
        });
    if background_start && tray_expected {
        windowless.store(true, std::sync::atomic::Ordering::Release);
        app = app.windowless();
    }
    // The id panels match the window to its .desktop entry by (Wayland app_id, X11 WM_CLASS).
    // The same id the notifications use; the entry is packaging/linux/org.freenet.River.desktop.
    #[cfg(target_os = "linux")]
    rune::set_app_id("org.freenet.River");
    // The window opens where it was last, on a display that is still there. Rune lists the
    // displays only to a window factory, so the app is started through one.
    let saved = river_app::window_state::load();
    // Rune ends a quit with the process, running no destructors and nothing after
    // `run_windows_with` returns, so the tray icon is taken off the bar in its last step.
    #[cfg(any(windows, target_os = "macos"))]
    rune::fast_exit(tray::stop);
    rune::run_windows_with(rune::RunOptions::default(), move |displays| {
        let spec = rune::WindowSpec::from_app("river", app);
        let (options, maximized) =
            window_place::open_options(spec.options.clone(), saved, displays);
        let mut spec = spec;
        spec.options = options;
        [spec.maximized(maximized)]
    });
    // The window closed normally: this start was not a failed one.
    if let Some(u) = on_exit {
        u.clean_exit(started.elapsed());
    }
    #[cfg(any(windows, target_os = "macos"))]
    tray::stop();
    drop(instance);
    #[cfg(windows)]
    console::finished();
}

/// `--node-check`: say which node the arguments and environment name, and exit without opening a
/// window. 0 for a usable address, 2 for one that isn't. For scripts, and so the address rules
/// can be tested through the real binary.
fn node_check() -> ! {
    let dirs = directories::ProjectDirs::from("", "Freenet", "River");
    let dir = dirs.as_ref().map(|d| d.config_local_dir().to_owned());
    let startup = NodeChoice::startup(std::env::args_os(), dir.as_deref());
    use std::io::Write;
    match startup.problem {
        Some(problem) => {
            let _ = writeln!(std::io::stderr(), "river: {problem}");
            std::process::exit(2);
        }
        None => {
            let _ = writeln!(std::io::stdout(), "node {}", startup.choice.address);
            std::process::exit(0);
        }
    }
}

/// Tell the person something when nobody may be reading stderr (a launcher, a Windows release
/// build with no console): on stderr (or the active diagnostics log), and as a notification where
/// there is one to show.
fn tell_user(line: &str) {
    if log::active().is_some() {
        river_app::diag!("river: {line}");
    } else {
        say(line);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if !std::io::stderr().is_terminal() {
        // Fail closed for XDG servers that parse Pango markup (matches `notify::xdg`), and bound
        // the D-Bus call so a missing or stalled notification daemon cannot hang process exit.
        let body = escape_xdg_markup(line);
        let _ = run_bounded(std::time::Duration::from_secs(2), move || {
            let mut note = notify_rust::Notification::new();
            note.appname("River").summary("River").body(&body);
            let _ = note.show();
        });
    }
    #[cfg(windows)]
    {
        let mut note = notify_rust::Notification::new();
        note.appname("River")
            .summary("River")
            .body(line)
            .app_id("org.freenet.River");
        let _ = note.show();
    }
}

/// Escape characters that XDG notification daemons (such as dunst) interpret as Pango markup.
#[cfg(all(unix, not(target_os = "macos")))]
fn escape_xdg_markup(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Run `f` on a detached helper thread and wait up to `timeout` for it to finish.
/// Returns `true` if `f` completed before the deadline, `false` if it timed out, panicked, or the
/// thread could not be spawned.
#[cfg(all(unix, not(target_os = "macos")))]
fn run_bounded(timeout: std::time::Duration, f: impl FnOnce() + Send + 'static) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    if std::thread::Builder::new()
        .name("river-tell-user".into())
        .spawn(move || {
            f();
            let _ = tx.send(());
        })
        .is_err()
    {
        return false;
    }
    rx.recv_timeout(timeout).is_ok()
}

/// A line on stderr, which may not exist (a closed stream must not panic).
fn say(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "river: {line}");
}

/// Whether the CLI arguments ask for `--help` / `-h` before `--`, ignoring values
/// passed to value-taking options (such as `--node --help`) and handling non-UTF-8
/// arguments without panicking.
fn wants_help(args: impl IntoIterator<Item = std::ffi::OsString>) -> bool {
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if arg == "--help" || arg == "-h" {
            return true;
        }
        if arg == "--node" || arg == "--snap" || arg == "--scene" || arg == "--script" {
            let _ = iter.next();
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::wants_help;
    use std::ffi::OsString;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn wants_help_handles_flags_values_separator_and_non_utf8() {
        assert!(wants_help(os(&["river", "--help"])));
        assert!(wants_help(os(&["river", "-h"])));
        assert!(wants_help(os(&[
            "river",
            "--node",
            "127.0.0.1:7509",
            "--help"
        ])));
        assert!(!wants_help(os(&["river", "--", "--help"])));
        assert!(!wants_help(os(&["river", "--node", "--help"])));
        assert!(!wants_help(os(&["river", "--snap", "-h"])));
        assert!(!wants_help(os(&["river", "--scene", "--help"])));
        assert!(!wants_help(os(&["river", "--script", "-h"])));
        assert!(!wants_help(os(&["river", "--version"])));

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let non_utf8 = OsString::from_vec(vec![0xff, 0xfe]);
            assert!(wants_help(vec![
                OsString::from("river"),
                non_utf8,
                OsString::from("--help"),
            ]));
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn escape_xdg_markup_escapes_ampersands_before_angle_brackets() {
        assert_eq!(
            super::escape_xdg_markup("a & <b> <c>"),
            "a &amp; &lt;b&gt; &lt;c&gt;"
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn run_bounded_returns_true_when_fast_and_false_on_timeout() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        // Far longer than a busy machine takes to schedule a thread; a healthy run never waits it out.
        const GENEROUS: Duration = Duration::from_secs(60);

        assert!(super::run_bounded(GENEROUS, || {}));

        let (release_tx, release_rx) = mpsc::channel::<()>();
        let started = Instant::now();
        let completed = super::run_bounded(Duration::from_millis(30), move || {
            // Blocks until released below. The limit only ends the test if `run_bounded` waits for us.
            let _ = release_rx.recv_timeout(GENEROUS * 2);
        });
        assert!(!completed, "blocking work must time out");
        assert!(
            started.elapsed() < GENEROUS,
            "timeout must return without waiting for the work, took {:?}",
            started.elapsed()
        );
        let _ = release_tx.send(());
    }
}

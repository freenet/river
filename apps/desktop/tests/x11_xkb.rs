//! Linux X11 startup check for `libxkbcommon-x11.so.0`.
//!
//! Shadowing `libxkbcommon-x11.so.0` and `libxkbcommon-x11.so` with empty files via
//! `LD_LIBRARY_PATH` makes `dlopen` fail identically to a minimal X11 system without the
//! package installed, without needing mount namespaces or root privileges.
#![cfg(target_os = "linux")]

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

fn prepare_shadow_lib_dir(root: &Path) -> std::path::PathBuf {
    let lib_dir = root.join("fake_lib");
    std::fs::create_dir_all(&lib_dir).expect("create fake_lib dir");
    // Empty files cause glibc's dlopen to fail with "file too short" rather than falling
    // through to the system library path.
    std::fs::write(lib_dir.join("libxkbcommon-x11.so.0"), b"").expect("create shadow .so.0");
    std::fs::write(lib_dir.join("libxkbcommon-x11.so"), b"").expect("create shadow .so");
    lib_dir
}

fn prepended_ld_library_path(lib_dir: &Path) -> OsString {
    let mut paths = vec![lib_dir.to_path_buf()];
    if let Some(existing) = std::env::var_os("LD_LIBRARY_PATH") {
        paths.extend(std::env::split_paths(&existing).filter(|p| !p.as_os_str().is_empty()));
    }
    std::env::join_paths(paths).expect("join LD_LIBRARY_PATH")
}

fn base_command(root: &Path, lib_dir: &Path) -> Command {
    let runtime = root.join("runtime");
    std::fs::create_dir_all(&runtime).expect("create runtime dir");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_river"));
    cmd.env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("LD_LIBRARY_PATH", prepended_ld_library_path(lib_dir))
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("FREENET_NODE");
    cmd
}

#[test]
fn missing_libxkbcommon_x11_exits_cleanly_without_panic_or_updater_strike() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let lib_dir = prepare_shadow_lib_dir(tmp.path());

    // Set up an active updater probation record so we verify missing system libraries do not
    // count as failed update starts or trigger a rollback.
    let state_dir = tmp.path().join("data").join("river");
    std::fs::create_dir_all(&state_dir).expect("create update state dir");
    let install = tmp.path().join("river-installed");
    std::fs::write(&install, b"the swapped-in binary").expect("write fake install");
    let version = env!("CARGO_PKG_VERSION");
    let state = format!(
        r#"{{"probation":{{"from":"0.0.1","to":"{version}","install_path":"{}","previous":"{}","previous_sha256":"00","starts":0}}}}"#,
        install.display(),
        tmp.path().join("nothing-here").display()
    );
    let state_file = state_dir.join("update-state.json");
    std::fs::write(&state_file, state).expect("write update-state.json");

    let out = base_command(tmp.path(), &lib_dir)
        .env("DISPLAY", ":99")
        .output()
        .expect("spawn river");

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected exit code 1 (clean error), got {:?}; stderr:\n{stderr}",
        out.status
    );
    assert!(
        !stderr.contains("panicked") && !stderr.contains("xkbcommon-dl"),
        "expected a clean error rather than a panic; stderr:\n{stderr}"
    );
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("river: ") && line.contains("libxkbcommon-x11.so.0")),
        "expected plain unstamped `river: ` line on piped stderr; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("libxkbcommon-x11.so.0")
            && stderr.contains("libxkbcommon-x11-0")
            && stderr.contains("libxkbcommon-x11 (Fedora, Arch)"),
        "expected actionable package guidance; stderr:\n{stderr}"
    );

    let after = std::fs::read_to_string(&state_file).expect("read update-state.json");
    assert!(
        after.contains(r#""starts":0"#) || after.contains(r#""starts": 0"#),
        "missing X11 library must not increment updater probation starts: {after}"
    );
    assert_eq!(
        std::fs::read(&install).expect("read fake install"),
        b"the swapped-in binary",
        "installed binary must not be rolled back"
    );
}

#[test]
fn desktop_launcher_records_missing_libxkbcommon_x11_in_diagnostics_log() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let lib_dir = prepare_shadow_lib_dir(tmp.path());

    // Simulate a .desktop launcher start where stderr points to /dev/null: log::start must
    // redirect fd 2 to `<config_dir>/logs/river.log` before x11_check reports the error.
    let status = base_command(tmp.path(), &lib_dir)
        .env("DISPLAY", ":99")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("spawn river with null stderr");

    assert_eq!(
        status.code(),
        Some(1),
        "expected exit code 1 for launcher start without libxkbcommon-x11, got {status:?}"
    );

    let log_path = tmp
        .path()
        .join("config")
        .join("river")
        .join("logs")
        .join("river.log");
    let log = std::fs::read_to_string(&log_path)
        .unwrap_or_else(|e| panic!("expected diagnostics log at {}: {e}", log_path.display()));
    // Matches `apps/desktop/tests/log_file.rs` (`2026-11-23T14:05:09.123Z river: ...`).
    let has_stamped_error = log.lines().any(|line| {
        line.len() > 32
            && line.as_bytes()[4] == b'-'
            && line.as_bytes()[10] == b'T'
            && line.as_bytes()[23] == b'Z'
            && line[25..].starts_with("river: ")
            && line.contains("libxkbcommon-x11.so.0")
            && line.contains("libxkbcommon-x11-0")
    });
    assert!(
        has_stamped_error,
        "expected timestamped X11 library error line in river.log:\n{log}"
    );
}

#[test]
fn cli_flags_succeed_when_libxkbcommon_x11_is_missing() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let lib_dir = prepare_shadow_lib_dir(tmp.path());

    for flag in ["--help", "--version", "--node-check"] {
        let out = base_command(tmp.path(), &lib_dir)
            .env("DISPLAY", ":99")
            .arg(flag)
            .output()
            .expect("spawn river");
        assert!(
            out.status.success(),
            "river {flag} should succeed without libxkbcommon-x11; status={:?}, stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn wayland_and_no_display_skip_x11_xkb_check() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let lib_dir = prepare_shadow_lib_dir(tmp.path());

    // Wayland present alongside DISPLAY: winit picks Wayland, so X11 xkb preflight must not fire
    // and execution must reach Rune/winit's event loop setup.
    let wayland_out = base_command(tmp.path(), &lib_dir)
        .env("WAYLAND_DISPLAY", "river-nonexistent-wayland-socket")
        .env("DISPLAY", ":99")
        .output()
        .expect("spawn river with WAYLAND_DISPLAY");
    let wayland_err = String::from_utf8_lossy(&wayland_out.stderr);
    assert_eq!(
        wayland_out.status.code(),
        Some(1),
        "expected clean Rune event-loop exit 1 on nonexistent Wayland socket, got {:?}; stderr:\n{wayland_err}",
        wayland_out.status
    );
    assert!(
        wayland_err.contains("event loop:")
            && !wayland_err.contains("libxkbcommon-x11")
            && !wayland_err.contains("panicked"),
        "Wayland session should bypass libxkbcommon-x11 check and reach Rune event loop; stderr:\n{wayland_err}"
    );

    // Neither Wayland nor X11 display set: winit reports missing display, not libxkbcommon-x11.
    let nodisp_out = base_command(tmp.path(), &lib_dir)
        .output()
        .expect("spawn river without display");
    let nodisp_err = String::from_utf8_lossy(&nodisp_out.stderr);
    assert_eq!(
        nodisp_out.status.code(),
        Some(1),
        "expected clean Rune event-loop exit 1 with no display, got {:?}; stderr:\n{nodisp_err}",
        nodisp_out.status
    );
    assert!(
        nodisp_err.contains("event loop:")
            && !nodisp_err.contains("libxkbcommon-x11")
            && !nodisp_err.contains("panicked"),
        "headless env should bypass libxkbcommon-x11 check and reach Rune event loop; stderr:\n{nodisp_err}"
    );
}

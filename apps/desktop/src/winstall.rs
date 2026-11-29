//! A Windows `river.exe` that installs itself, the way Freenet's `freenet.exe` does.
//!
//! The download is one signed `river.exe`. Run from anywhere but the install folder
//! (`%LOCALAPPDATA%\Programs\River`), it shows an install screen ([`river_app::self_install`]):
//! Install copies the program there, adds a Start menu shortcut and an Apps & features entry,
//! and starts the installed copy; "Run without installing" starts this copy as it is. Nothing
//! needs administrator rights: every place written is the user's own.
//!
//! The installed `river.exe` is the file the self-updater (`update/windows.rs`) replaces in
//! place, so updates need nothing from here. `river.exe --uninstall` undoes the install (see
//! [`uninstall`]).
//!
//! The decisions (is this the install location, should the offer show, what the Apps & features
//! entry says) are plain functions that build and are tested on every platform. What touches
//! the disk, the registry and the shell is Windows only.

// The Windows half is the only user of most of this outside the tests.
#![cfg_attr(not(windows), allow(dead_code))]

use std::path::{Path, PathBuf};

use river_app::self_install::Kind;

use crate::release::Version;

/// The folder under `%LOCALAPPDATA%` River installs into: `Programs\River`, where Windows puts
/// per-user programs.
pub const INSTALL_SUBDIR: [&str; 2] = ["Programs", "River"];
pub const EXE_NAME: &str = "river.exe";
/// The registry key Apps & features lists, under `HKEY_CURRENT_USER`.
pub const UNINSTALL_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\River";
pub const PUBLISHER: &str = "Freenet Project Inc";
pub const INSTALL_FLAG: &str = "--install";
pub const UNINSTALL_FLAG: &str = "--uninstall";
/// With `--uninstall`: do not ask first.
pub const YES_FLAG: &str = "--yes";
/// The internal second step of an uninstall (see [`uninstall`]). Takes the install folder.
pub const FINISH_FLAG: &str = "--uninstall-finish";
/// Set to anything to never show the install screen (scripts, test runs).
pub const NO_OFFER_ENV: &str = "RIVER_NO_INSTALL_OFFER";
/// A file in River's config folder: the person chose "Run without installing", so the screen is
/// not shown again until `--install` is given.
pub const DECLINED_FILE: &str = "install-offer-declined";

/// Where River installs, given `%LOCALAPPDATA%`.
pub fn install_dir(local_app_data: &Path) -> PathBuf {
    let mut dir = local_app_data.to_path_buf();
    dir.extend(INSTALL_SUBDIR);
    dir
}

/// Where the Start menu shortcut goes, given `%APPDATA%`.
pub fn shortcut_path(app_data: &Path) -> PathBuf {
    let mut p = app_data.to_path_buf();
    p.extend([
        "Microsoft",
        "Windows",
        "Start Menu",
        "Programs",
        "River.lnk",
    ]);
    p
}

/// A Windows path in one spelling for comparing: `\\?\` dropped, one kind of slash, no trailing
/// slash, lower case (Windows paths are case-insensitive). Text, not `Path` parts, so it means
/// the same on every platform the tests run on.
fn folded(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\");
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    s.trim_end_matches('\\').to_lowercase()
}

/// Whether `exe` is a file in the install folder under `local_app_data`.
pub fn is_install_location(exe: &Path, local_app_data: &Path) -> bool {
    let exe = folded(exe);
    let dir = folded(&install_dir(local_app_data));
    exe.rsplit_once('\\')
        .is_some_and(|(parent, name)| parent == dir && !name.is_empty())
}

/// Whether `exe` is a cargo build (`target\debug` or `target\release`), which is run to develop
/// River, not installed.
fn is_cargo_build(exe: &Path) -> bool {
    let s = folded(exe);
    s.contains(r"\target\debug\") || s.contains(r"\target\release\")
}

/// Whether the command line is a plain start: nothing but the options an ordinary launch can
/// carry. Anything else (`--snap`, `--self-update`, `--background`, a flag a later River adds) is
/// a tool, a script or a start at login, and none of those should meet an install screen.
pub fn is_plain_launch<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let arg = arg.as_ref().to_string_lossy();
        match arg.as_ref() {
            INSTALL_FLAG | crate::cpu_render::FLAG => {}
            // The node address that follows is the flag's, not another option.
            "--node" => {
                args.next();
            }
            a if a.starts_with("--node=") => {}
            _ => return false,
        }
    }
    true
}

/// Everything the decision to show the install screen depends on.
pub struct Situation<'a> {
    pub exe: &'a Path,
    pub local_app_data: &'a Path,
    /// The arguments after the program's name.
    pub args: &'a [std::ffi::OsString],
    pub declined: bool,
    pub opted_out: bool,
}

/// Whether to show the install screen instead of starting River.
pub fn offer_wanted(s: &Situation<'_>) -> bool {
    if s.opted_out
        || is_install_location(s.exe, s.local_app_data)
        || is_cargo_build(s.exe)
        || !is_plain_launch(s.args)
    {
        return false;
    }
    let forced = s.args.iter().any(|a| a == INSTALL_FLAG);
    forced || !s.declined
}

/// What installing `this` does to the River that `installed` says is there. `exists`: a file is
/// in the install folder; `installed` is the version it reported, if it did.
pub fn kind_for(exists: bool, installed: Option<Version>, this: Version) -> Kind {
    match (exists, installed) {
        (false, _) => Kind::Fresh,
        (true, None) => Kind::Reinstall,
        (true, Some(v)) if v < this => Kind::Update {
            installed: v.to_string(),
        },
        (true, Some(v)) if v > this => Kind::Older {
            installed: v.to_string(),
        },
        (true, Some(_)) => Kind::Reinstall,
    }
}

/// `river 0.1.3` (what `--version` prints) to its version.
pub fn parse_version_output(out: &str) -> Option<Version> {
    crate::release::parse_version(out.trim().strip_prefix("river ")?).ok()
}

/// A value in the Apps & features entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Text(String),
    Number(u32),
}

/// The Apps & features entry for River installed at `exe`, as (name, value) pairs. The names are
/// the ones Windows reads; `UninstallString` runs `river.exe --uninstall`, which asks first.
pub fn uninstall_entry(exe: &Path, version: &str) -> Vec<(&'static str, Value)> {
    let text = |s: &str| Value::Text(s.to_owned());
    let exe = exe.to_string_lossy().into_owned();
    // Text, not `Path::parent`, so it means the same where the tests run on another platform.
    let dir = exe
        .rsplit_once(['\\', '/'])
        .map_or("", |(dir, _)| dir)
        .to_owned();
    vec![
        ("DisplayName", text("River")),
        ("DisplayVersion", text(version)),
        ("Publisher", text(PUBLISHER)),
        ("InstallLocation", text(&dir)),
        ("DisplayIcon", text(&exe)),
        (
            "UninstallString",
            text(&format!("\"{exe}\" {UNINSTALL_FLAG}")),
        ),
        ("NoModify", Value::Number(1)),
        ("NoRepair", Value::Number(1)),
    ]
}

#[cfg(windows)]
mod imp;
#[cfg(windows)]
pub use imp::{maybe_offer, uninstall_command};

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    const LOCAL: &str = r"C:\Users\Ana\AppData\Local";

    fn args(a: &[&str]) -> Vec<OsString> {
        a.iter().map(OsString::from).collect()
    }

    fn wanted(exe: &str, a: &[&str], declined: bool) -> bool {
        offer_wanted(&Situation {
            exe: Path::new(exe),
            local_app_data: Path::new(LOCAL),
            args: &args(a),
            declined,
            opted_out: false,
        })
    }

    #[test]
    fn the_install_folder_is_programs_river_under_local_app_data() {
        let dir = folded(&install_dir(Path::new(LOCAL)));
        assert_eq!(dir, r"c:\users\ana\appdata\local\programs\river");
    }

    #[test]
    fn the_shortcut_goes_in_the_users_start_menu_programs() {
        let p = folded(&shortcut_path(Path::new(r"C:\Users\Ana\AppData\Roaming")));
        assert_eq!(
            p,
            r"c:\users\ana\appdata\roaming\microsoft\windows\start menu\programs\river.lnk"
        );
    }

    #[test]
    fn the_install_location_is_recognised_however_the_path_is_spelled() {
        let local = Path::new(LOCAL);
        for exe in [
            r"C:\Users\Ana\AppData\Local\Programs\River\river.exe",
            r"c:\users\ana\appdata\local\programs\river\RIVER.EXE",
            r"C:/Users/Ana/AppData/Local/Programs/River/river.exe",
            r"\\?\C:\Users\Ana\AppData\Local\Programs\River\river.exe",
            // A copy the updater renamed aside is still in the folder.
            r"C:\Users\Ana\AppData\Local\Programs\River\.river-old-1-0.exe",
        ] {
            assert!(is_install_location(Path::new(exe), local), "{exe}");
        }
    }

    #[test]
    fn other_places_are_not_the_install_location() {
        let local = Path::new(LOCAL);
        for exe in [
            r"C:\Users\Ana\Downloads\river.exe",
            r"C:\Users\Ana\AppData\Local\Programs\River2\river.exe",
            r"C:\Users\Ana\AppData\Local\Programs\River\sub\river.exe",
            r"C:\Users\Ana\AppData\Local\Programs\river.exe",
            r"C:\Users\Bob\AppData\Local\Programs\River\river.exe",
            r"C:\Program Files\River\river.exe",
            "river.exe",
            "",
        ] {
            assert!(!is_install_location(Path::new(exe), local), "{exe}");
        }
    }

    #[test]
    fn a_plain_launch_is_offered_the_install() {
        let downloads = r"C:\Users\Ana\Downloads\river.exe";
        assert!(wanted(downloads, &[], false));
        assert!(wanted(downloads, &["--node", "10.0.0.2:7509"], false));
        assert!(wanted(
            downloads,
            &["--node=10.0.0.2:7509", "--cpu-render"],
            false
        ));
    }

    #[test]
    fn tools_scripts_and_start_at_login_are_never_offered_the_install() {
        let downloads = r"C:\Users\Ana\Downloads\river.exe";
        for a in [
            &["--version"][..],
            &["-V"],
            &["--snap", "out.png"],
            &["--scene", "chat"],
            &["--list-scenes"],
            &["--self-update"],
            &["--update-status"],
            &["--system-info"],
            &["--gpu-probe"],
            &["--node-check"],
            &["--background"],
            &["--uninstall"],
            &["--tree"],
            &["--script", "x"],
            // A stray value is not a plain launch either.
            &["something"],
        ] {
            assert!(!wanted(downloads, a, false), "{a:?}");
        }
    }

    #[test]
    fn the_installed_copy_and_cargo_builds_are_not_offered_the_install() {
        assert!(!wanted(
            r"C:\Users\Ana\AppData\Local\Programs\River\river.exe",
            &[],
            false
        ));
        assert!(!wanted(
            r"C:\src\river\apps\target\debug\river.exe",
            &[],
            false
        ));
        assert!(!wanted(
            r"C:\src\river\apps\target\release\river.exe",
            &[],
            false
        ));
        let opted_out = offer_wanted(&Situation {
            exe: Path::new(r"C:\Users\Ana\Downloads\river.exe"),
            local_app_data: Path::new(LOCAL),
            args: &[],
            declined: false,
            opted_out: true,
        });
        assert!(!opted_out);
    }

    #[test]
    fn running_without_installing_is_remembered_until_install_is_asked_for() {
        let downloads = r"C:\Users\Ana\Downloads\river.exe";
        assert!(!wanted(downloads, &[], true));
        assert!(wanted(downloads, &["--install"], true));
        assert!(wanted(downloads, &["--install"], false));
    }

    #[test]
    fn the_screen_says_what_installing_would_do_to_what_is_there() {
        let v = |a, b, c| Version(a, b, c);
        assert_eq!(kind_for(false, None, v(0, 1, 4)), Kind::Fresh);
        assert_eq!(kind_for(false, Some(v(0, 1, 3)), v(0, 1, 4)), Kind::Fresh);
        assert_eq!(
            kind_for(true, Some(v(0, 1, 3)), v(0, 1, 4)),
            Kind::Update {
                installed: "0.1.3".into()
            }
        );
        assert_eq!(
            kind_for(true, Some(v(0, 1, 4)), v(0, 1, 4)),
            Kind::Reinstall
        );
        assert_eq!(
            kind_for(true, Some(v(0, 2, 0)), v(0, 1, 4)),
            Kind::Older {
                installed: "0.2.0".into()
            }
        );
        // A file is there but would not say what it is: put this one over it.
        assert_eq!(kind_for(true, None, v(0, 1, 4)), Kind::Reinstall);
    }

    #[test]
    fn the_installed_version_is_read_from_what_version_prints() {
        assert_eq!(
            parse_version_output("river 0.1.3\r\n"),
            Some(Version(0, 1, 3))
        );
        assert_eq!(parse_version_output("river 0.1\n"), None);
        assert_eq!(parse_version_output("freenet 0.1.3"), None);
        assert_eq!(parse_version_output(""), None);
    }

    #[test]
    fn the_apps_and_features_entry_names_river_and_how_to_remove_it() {
        let exe = Path::new(r"C:\Users\Ana\AppData\Local\Programs\River\river.exe");
        let entry = uninstall_entry(exe, "0.1.4");
        let get = |name: &str| {
            entry
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| panic!("no {name}"))
        };
        let text = |s: &str| Value::Text(s.to_owned());
        assert_eq!(get("DisplayName"), text("River"));
        assert_eq!(get("DisplayVersion"), text("0.1.4"));
        assert_eq!(get("Publisher"), text("Freenet Project Inc"));
        assert_eq!(
            get("InstallLocation"),
            text(r"C:\Users\Ana\AppData\Local\Programs\River")
        );
        assert_eq!(get("DisplayIcon"), text(&exe.to_string_lossy()));
        assert_eq!(
            get("UninstallString"),
            text(r#""C:\Users\Ana\AppData\Local\Programs\River\river.exe" --uninstall"#)
        );
        assert_eq!(get("NoModify"), Value::Number(1));
        assert_eq!(get("NoRepair"), Value::Number(1));
        assert!(
            UNINSTALL_SUBKEY.ends_with(r"CurrentVersion\Uninstall\River"),
            "Apps & features reads this key"
        );
    }
}

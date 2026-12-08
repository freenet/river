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
/// Prints who signed this exe and exits 0 only if the install would accept it. The release job
/// runs it on the signed `river.exe`, so the Rust signature check is exercised on a real file.
pub const CHECK_SIGNER_FLAG: &str = "--check-install-signer";
/// Set to anything to never show the install screen (scripts, test runs).
pub const NO_OFFER_ENV: &str = "RIVER_NO_INSTALL_OFFER";
/// A file in River's config folder: the person chose "Run without installing", so the screen is
/// not shown again until `--install` is given.
pub const DECLINED_FILE: &str = "install-offer-declined";

/// What the command line asks of the uninstall and signer-check entry points.
#[derive(Debug, PartialEq, Eq)]
pub enum Cli {
    Uninstall { yes: bool },
    Finish,
    CheckSigner,
}

/// `args` (without the program name) as one of those commands, or `None` for any other start.
/// `--yes` may come before or after `--uninstall`; alone it means nothing.
pub fn parse_command(args: &[std::ffi::OsString]) -> Option<Cli> {
    let first = args.first()?.to_string_lossy();
    match first.as_ref() {
        FINISH_FLAG => Some(Cli::Finish),
        CHECK_SIGNER_FLAG => Some(Cli::CheckSigner),
        _ => {
            let is = |a: &std::ffi::OsString, flag: &str| a == flag;
            let only_ours = args
                .iter()
                .all(|a| is(a, UNINSTALL_FLAG) || is(a, YES_FLAG));
            (only_ours && args.iter().any(|a| is(a, UNINSTALL_FLAG))).then(|| Cli::Uninstall {
                yes: args.iter().any(|a| is(a, YES_FLAG)),
            })
        }
    }
}

/// `\\?\C:\x` -> `C:\x` and `\\?\UNC\host\share\x` -> `\\host\share\x`: the plain spelling
/// `canonicalize` replaces with its verbatim form. Any other path is returned as it is.
pub fn plain_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match s.strip_prefix(r"\\?\") {
        Some(rest)
            if rest.len() >= 3
                && rest.as_bytes()[0].is_ascii_alphabetic()
                && rest.as_bytes()[1] == b':'
                && rest.as_bytes()[2] == b'\\' =>
        {
            PathBuf::from(rest)
        }
        _ => p.to_path_buf(),
    }
}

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

/// Whether `exe` is a file in the folder `dir`.
pub fn is_in_dir(exe: &Path, dir: &Path) -> bool {
    let (exe, dir) = (folded(exe), folded(dir));
    exe.rsplit_once('\\')
        .is_some_and(|(parent, name)| parent == dir && !name.is_empty())
}

/// Whether `exe` is a file in the install folder under `local_app_data`. Both must already be
/// in one spelling (see `imp::is_installed_copy`, which resolves links and short names).
pub fn is_install_location(exe: &Path, local_app_data: &Path) -> bool {
    is_in_dir(exe, &install_dir(local_app_data))
}

/// Whether `exe` is a cargo build: `river.exe` directly in `target\debug` or `target\release`,
/// or in one of those under a target-triple folder. Those are run to develop River, not
/// installed. A folder that merely has such a name above the exe does not count.
fn is_cargo_build(exe: &Path) -> bool {
    let s = folded(exe);
    let parts: Vec<&str> = s.split('\\').collect();
    let n = parts.len();
    if n < 3 || parts[n - 1] != EXE_NAME || !matches!(parts[n - 2], "debug" | "release") {
        return false;
    }
    parts[n - 3] == "target" || (n >= 4 && parts[n - 4] == "target")
}

/// What the decline marker holds for a copy of River: its version and where it is.
pub fn decline_marker(version: &str, exe: &Path) -> String {
    format!("{version}\n{}\n", folded(exe))
}

/// Whether `marker` (the file's text, if there is one) records that this very copy, at this
/// version, was chosen to run without installing. A new version, or the file moved, is asked
/// about again once.
pub fn is_declined(marker: Option<&str>, version: &str, exe: &Path) -> bool {
    marker.is_some_and(|m| m == decline_marker(version, exe))
}

/// The arguments to start the installed copy (or a copy that runs here) with: the ones this launch
/// had, without the one that asked for the install screen.
pub fn forwarded_args(args: &[std::ffi::OsString]) -> Vec<std::ffi::OsString> {
    args.iter()
        .filter(|a| *a != INSTALL_FLAG)
        .cloned()
        .collect()
}

/// `YYYYMMDD` for a time in seconds since 1970 (UTC), the form Apps & features reads
/// `InstallDate` in.
pub fn install_date(unix_secs: u64) -> String {
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = (unix_secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}{:02}{:02}", if m <= 2 { y + 1 } else { y }, m, d)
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
pub fn uninstall_entry(
    exe: &Path,
    version: &str,
    size_bytes: u64,
    date: &str,
) -> Vec<(&'static str, Value)> {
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
        ("InstallDate", text(date)),
        // In KB, as Apps & features shows it.
        (
            "EstimatedSize",
            Value::Number(size_bytes.div_ceil(1024) as u32),
        ),
        ("NoModify", Value::Number(1)),
        ("NoRepair", Value::Number(1)),
    ]
}

#[cfg(windows)]
mod imp;
#[cfg(windows)]
pub use imp::{maybe_offer, refresh_registration, uninstall_command};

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
            &["--help"],
            &["-h"],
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
        let entry = uninstall_entry(exe, "0.1.4", 5_000_001, "20261129");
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
        assert_eq!(get("InstallDate"), text("20261129"));
        assert_eq!(get("EstimatedSize"), Value::Number(4883));
        assert_eq!(get("NoModify"), Value::Number(1));
        assert_eq!(get("NoRepair"), Value::Number(1));
        assert!(
            UNINSTALL_SUBKEY.ends_with(r"CurrentVersion\Uninstall\River"),
            "Apps & features reads this key"
        );
    }

    #[test]
    fn only_cargo_output_folders_count_as_cargo_builds() {
        for exe in [
            r"C:\src\river\apps\target\debug\river.exe",
            r"C:\src\river\apps\target\release\river.exe",
            r"C:\src\river\apps\target\x86_64-pc-windows-gnu\release\river.exe",
        ] {
            assert!(is_cargo_build(Path::new(exe)), "{exe}");
        }
        for exe in [
            // A folder that merely has such a name above the exe, or another program.
            r"C:\Users\Ana\target\release\Downloads\river.exe",
            r"C:\Users\Ana\target\release\river-old.exe",
            r"C:\Users\Ana\release\river.exe",
            r"C:\Users\Ana\Downloads\river.exe",
        ] {
            assert!(!is_cargo_build(Path::new(exe)), "{exe}");
        }
    }

    #[test]
    fn a_decline_holds_only_for_that_copy_at_that_version() {
        let exe = Path::new(r"C:\Users\Ana\Downloads\river.exe");
        let marker = decline_marker("0.1.4", exe);
        assert!(is_declined(Some(&marker), "0.1.4", exe));
        // The same copy's path spelled another way.
        assert!(is_declined(
            Some(&marker),
            "0.1.4",
            Path::new("c:/users/ana/downloads/RIVER.EXE")
        ));
        assert!(
            !is_declined(Some(&marker), "0.1.5", exe),
            "a new version is asked about again"
        );
        assert!(!is_declined(
            Some(&marker),
            "0.1.4",
            Path::new(r"C:\Users\Ana\Desktop\river.exe")
        ));
        assert!(!is_declined(None, "0.1.4", exe));
        assert!(
            !is_declined(Some(""), "0.1.4", exe),
            "an empty marker from an older build"
        );
    }

    #[test]
    fn the_install_flag_is_not_passed_on() {
        assert_eq!(
            forwarded_args(&args(&[
                "--install",
                "--node",
                "10.0.0.2:7509",
                "--cpu-render"
            ])),
            args(&["--node", "10.0.0.2:7509", "--cpu-render"])
        );
        assert!(forwarded_args(&[]).is_empty());
    }

    #[test]
    fn the_install_date_is_year_month_day() {
        assert_eq!(install_date(0), "19700101");
        assert_eq!(install_date(1_796_000_000), "20261130");
        assert_eq!(install_date(1_709_164_800), "20240229", "a leap day");
        assert_eq!(install_date(1_735_689_599), "20241231");
    }

    #[test]
    fn an_updater_started_river_is_never_offered_the_install() {
        // Rollback starts the previous build from River's data folder, and every restart of
        // the updater goes through these two places: both must set the opt-out the offer
        // honours (the offer is shown to a copy outside the install folder).
        let host = include_str!("update/host.rs");
        let from = host.find("fn restart_into").unwrap();
        // Only that function: up to the next item at column 0.
        let body = &host[from..];
        let end = body[1..].find("\n}\n").map_or(body.len(), |i| i + 1);
        assert!(
            body[..end].contains("NO_OFFER_ENV"),
            "restart_into must set it on the child"
        );
        let update = include_str!("update/mod.rs");
        let spawn = &update[update.find("self.installer.spawn(").unwrap()..];
        let window: String = spawn.chars().take(400).collect();
        assert!(
            window.contains("NO_OFFER_ENV"),
            "the updater's own spawn must set it"
        );
    }

    #[test]
    fn the_verbatim_prefix_is_stripped_for_windows_trust() {
        let plain = |s: &str| plain_path(Path::new(s));
        assert_eq!(
            plain(r"\\?\C:\Users\Ana\river.exe"),
            Path::new(r"C:\Users\Ana\river.exe")
        );
        assert_eq!(
            plain(r"\\?\UNC\host\share\river.exe"),
            Path::new(r"\\host\share\river.exe")
        );
        assert_eq!(
            plain(r"C:\already\plain.exe"),
            Path::new(r"C:\already\plain.exe")
        );
        // A volume-GUID path has no plain form.
        assert_eq!(
            plain(r"\\?\Volume{1234}\river.exe"),
            Path::new(r"\\?\Volume{1234}\river.exe")
        );
    }

    #[test]
    fn yes_is_accepted_before_or_after_uninstall() {
        let args = |v: &[&str]| v.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        let un = |yes| Some(Cli::Uninstall { yes });
        assert_eq!(parse_command(&args(&["--uninstall"])), un(false));
        assert_eq!(parse_command(&args(&["--uninstall", "--yes"])), un(true));
        assert_eq!(parse_command(&args(&["--yes", "--uninstall"])), un(true));
        assert_eq!(parse_command(&args(&["--yes"])), None);
        assert_eq!(parse_command(&args(&["--uninstall", "--node", "x"])), None);
        assert_eq!(parse_command(&args(&[])), None);
        assert_eq!(
            parse_command(&args(&["--uninstall-finish", "d", "1"])),
            Some(Cli::Finish)
        );
        assert_eq!(
            parse_command(&args(&["--check-install-signer"])),
            Some(Cli::CheckSigner)
        );
    }
}

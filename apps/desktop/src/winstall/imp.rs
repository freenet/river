//! The Windows half of [`super`]: the copy, the registry, the shortcut and the uninstall.

use std::ffi::OsString;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use river_app::self_install::{Failure, SelfInstallHost};
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
    REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegSetValueExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO, MessageBoxW,
};

use super::{
    DECLINED_FILE, EXE_NAME, FINISH_FLAG, INSTALL_FLAG, NO_OFFER_ENV, Situation, UNINSTALL_FLAG,
    UNINSTALL_SUBKEY, Value, YES_FLAG, install_dir, is_install_location, kind_for, offer_wanted,
    parse_version_output, shortcut_path, uninstall_entry,
};
use crate::release::Version;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;

/// Where one install keeps its pieces. Tests point it at a temporary folder and a key of their
/// own.
pub struct Layout {
    pub exe: PathBuf,
    pub shortcut: PathBuf,
    pub uninstall_key: String,
}

impl Layout {
    /// This user's real places.
    pub fn for_user() -> Option<Layout> {
        let base = directories::BaseDirs::new()?;
        Some(Layout {
            exe: install_dir(base.data_local_dir()).join(EXE_NAME),
            shortcut: shortcut_path(base.config_dir()),
            uninstall_key: UNINSTALL_SUBKEY.to_owned(),
        })
    }

    pub fn dir(&self) -> &Path {
        self.exe.parent().unwrap_or(&self.exe)
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Run `op` again for a moment while Windows says the file is in use or access is denied: a
/// scanner opens a new exe for a short while.
fn retry_in_use<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    const LOCK_VIOLATION: i32 = 33;
    let mut tries = 0;
    loop {
        match op() {
            Err(e)
                if tries < 40
                    && matches!(
                        e.raw_os_error(),
                        Some(ACCESS_DENIED | SHARING_VIOLATION | LOCK_VIOLATION)
                    ) =>
            {
                tries += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            other => return other,
        }
    }
}

// ---- registry ------------------------------------------------------------------------------

fn open_or_create(subkey: &str) -> Result<HKEY, u32> {
    let subkey = wide(subkey);
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: `subkey` is NUL-terminated and outlives the call, `key` is a valid out pointer,
    // and the optional pointer arguments are allowed to be null.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE | KEY_QUERY_VALUE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    };
    if status == ERROR_SUCCESS {
        Ok(key)
    } else {
        Err(status)
    }
}

/// Write `values` under `HKEY_CURRENT_USER\subkey`, creating the key.
fn write_values(subkey: &str, values: &[(&str, Value)]) -> Result<(), String> {
    let key = open_or_create(subkey)
        .map_err(|e| format!("couldn't create HKCU\\{subkey} (registry error {e})"))?;
    let mut result = Ok(());
    for (name, value) in values {
        let name_w = wide(name);
        let (kind, bytes): (u32, Vec<u8>) = match value {
            Value::Text(t) => (
                REG_SZ,
                wide(t).iter().flat_map(|u| u.to_le_bytes()).collect(),
            ),
            Value::Number(n) => (REG_DWORD, n.to_le_bytes().to_vec()),
        };
        // SAFETY: `name_w` is NUL-terminated; `bytes` is the value's data and its length is
        // passed with it; both outlive the call.
        let status = unsafe {
            RegSetValueExW(
                key,
                name_w.as_ptr(),
                0,
                kind,
                bytes.as_ptr(),
                bytes.len() as u32,
            )
        };
        if status != ERROR_SUCCESS {
            result = Err(format!(
                "couldn't write {name} under HKCU\\{subkey} (registry error {status})"
            ));
            break;
        }
    }
    // SAFETY: `key` was opened above and is closed once.
    unsafe { RegCloseKey(key) };
    result
}

/// The text value `name` under `HKEY_CURRENT_USER\subkey`, if it is there and is text.
#[cfg(test)]
fn read_text(subkey: &str, name: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegOpenKeyExW, RegQueryValueExW};
    let subkey = wide(subkey);
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: as in `open_or_create`.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let name = wide(name);
    let mut kind = 0u32;
    let mut buf = [0u16; 1024];
    let mut bytes = std::mem::size_of_val(&buf) as u32;
    // SAFETY: `buf` and `bytes` describe the same writable memory, which outlives the call.
    let status = unsafe {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null(),
            &mut kind,
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    // SAFETY: `key` was opened above and is closed once.
    unsafe { RegCloseKey(key) };
    if status != ERROR_SUCCESS || kind != REG_SZ {
        return None;
    }
    let units = (bytes as usize / 2).min(buf.len());
    let end = buf[..units].iter().position(|&c| c == 0).unwrap_or(units);
    Some(String::from_utf16_lossy(&buf[..end]))
}

/// Whether `HKEY_CURRENT_USER\subkey` exists.
#[cfg(test)]
fn key_exists(subkey: &str) -> bool {
    use windows_sys::Win32::System::Registry::RegOpenKeyExW;
    let subkey = wide(subkey);
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: as in `open_or_create`.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if status == ERROR_SUCCESS {
        // SAFETY: `key` was opened above and is closed once.
        unsafe { RegCloseKey(key) };
    }
    status == ERROR_SUCCESS
}

/// Delete `HKEY_CURRENT_USER\subkey` (a key with values and no subkeys). A key that is not
/// there is fine.
fn delete_key(subkey: &str) -> Result<(), String> {
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    let w = wide(subkey);
    // SAFETY: `w` is NUL-terminated and outlives the call.
    let status = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, w.as_ptr()) };
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(format!(
            "couldn't remove HKCU\\{subkey} (registry error {status})"
        ))
    }
}

// ---- shortcut ------------------------------------------------------------------------------

/// A `.lnk` at `lnk` that starts `target`.
fn create_shortcut(lnk: &Path, target: &Path) -> Result<(), String> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IPersistFile,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{HSTRING, Interface};

    if let Some(parent) = lnk.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("couldn't create {}: {e}", parent.display()))?;
    }
    // SAFETY: COM is initialised for this thread for the duration of the calls and released
    // after them if (and only if) this call initialised it; every interface is dropped before
    // `CoUninitialize`.
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = (|| -> windows::core::Result<()> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&HSTRING::from(target.as_os_str()))?;
            if let Some(dir) = target.parent() {
                link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
            }
            link.SetIconLocation(&HSTRING::from(target.as_os_str()), 0)?;
            link.SetDescription(&HSTRING::from("River"))?;
            let file: IPersistFile = link.cast()?;
            file.Save(&HSTRING::from(lnk.as_os_str()), true)
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        result.map_err(|e| format!("couldn't create the shortcut {}: {e}", lnk.display()))
    }
}

// ---- install -------------------------------------------------------------------------------

/// Put `src` in the install folder as `river.exe`: copied beside it first, then renamed over,
/// so a failed copy never leaves half a program where the updater and the shortcut look.
fn copy_exe(layout: &Layout, src: &Path) -> Result<(), String> {
    let dir = layout.dir();
    std::fs::create_dir_all(dir).map_err(|e| format!("couldn't create {}: {e}", dir.display()))?;
    let partial = dir.join(format!(".river-install-{}.exe", std::process::id()));
    let copied = retry_in_use(|| std::fs::copy(src, &partial))
        .map_err(|e| format!("couldn't copy River to {}: {}", dir.display(), explain(&e)));
    let placed = copied.and_then(|_| {
        retry_in_use(|| std::fs::rename(&partial, &layout.exe)).map_err(|e| {
            format!(
                "couldn't replace {}: {} Quit River if it is running.",
                layout.exe.display(),
                explain(&e)
            )
        })
    });
    if placed.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    placed
}

fn explain(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(5) => "access is denied.".to_owned(),
        Some(32 | 33) => "the file is in use.".to_owned(),
        _ => format!("{e}."),
    }
}

/// The Apps & features entry and the Start menu shortcut for the program at `layout.exe`.
/// Each failure is returned as words and does not stop the other.
fn register(layout: &Layout, version: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if let Err(e) = write_values(
        &layout.uninstall_key,
        &uninstall_entry(&layout.exe, version),
    ) {
        problems.push(e);
    }
    if let Err(e) = create_shortcut(&layout.shortcut, &layout.exe) {
        problems.push(e);
    }
    problems
}

/// Everything `register` made. A thing already gone is fine.
fn unregister(layout: &Layout) -> Vec<String> {
    let mut problems = Vec::new();
    if let Err(e) = delete_key(&layout.uninstall_key) {
        problems.push(e);
    }
    match std::fs::remove_file(&layout.shortcut) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => problems.push(format!(
            "couldn't remove {}: {e}",
            layout.shortcut.display()
        )),
    }
    problems
}

/// Copy `src` into place and register it. Fails only if the program could not be put in place;
/// what could not be registered comes back as warnings, since River runs without them.
pub fn install_into(layout: &Layout, src: &Path, version: &str) -> Result<Vec<String>, String> {
    copy_exe(layout, src)?;
    Ok(register(layout, version))
}

fn start_detached(exe: &Path, args: &[OsString]) -> std::io::Result<()> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS);
    crate::cpu_render::keep_sentinel_out(&mut cmd);
    cmd.spawn().map(|_| ())
}

fn installed_version(exe: &Path) -> Option<Version> {
    let mut child = Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
    parse_version_output(&out)
}

/// What the install screen does for the running `river.exe`.
struct Host {
    src: PathBuf,
    layout: Layout,
    config_dir: Option<PathBuf>,
    version: &'static str,
}

impl SelfInstallHost for Host {
    fn install(&self) -> Result<(), Failure> {
        // The installed program cannot be replaced while it runs, and a River from anywhere
        // else holds the same lock: either way, ask for it to be quit.
        if let Some(dir) = &self.config_dir
            && single_running(dir)
        {
            return Err(Failure::Running(
                "River is running. Quit it from its tray icon (right-click it, then Quit River), \
                 then press Try again."
                    .into(),
            ));
        }
        let warnings =
            install_into(&self.layout, &self.src, self.version).map_err(Failure::Other)?;
        for w in &warnings {
            river_app::diag!("river: install: {w}");
        }
        crate::autostart::repoint_login_item(&self.layout.exe);
        if let Some(dir) = &self.config_dir {
            let _ = std::fs::remove_file(dir.join(DECLINED_FILE));
        }
        start_detached(&self.layout.exe, &[]).map_err(|e| {
            Failure::Other(format!(
                "River was installed in {}, but starting it failed: {e}. Start it from the Start menu.",
                self.layout.dir().display()
            ))
        })
    }

    fn run_here(&self) {
        if let Some(dir) = &self.config_dir {
            let _ = std::fs::create_dir_all(dir);
            let _ = std::fs::write(dir.join(DECLINED_FILE), b"");
        }
        // The same command line, without the flag that asked for this screen.
        let args: Vec<OsString> = std::env::args_os()
            .skip(1)
            .filter(|a| a != INSTALL_FLAG)
            .collect();
        if let Err(e) = start_detached(&self.src, &args) {
            crate::tell_user(&format!("River could not start: {e}"));
        }
    }
}

fn single_running(dir: &Path) -> bool {
    crate::single::is_running(dir).unwrap_or(false)
}

/// Show the install screen if this `river.exe` is a plain launch from outside the install
/// folder. Returns true when it did (the window has closed and the process should exit), false
/// when River should start as usual.
pub fn maybe_offer() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let exe = exe.canonicalize().unwrap_or(exe);
    let (Some(layout), Some(base)) = (Layout::for_user(), directories::BaseDirs::new()) else {
        return false;
    };
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let config_dir = crate::host::config_local_dir();
    let situation = Situation {
        exe: &exe,
        local_app_data: base.data_local_dir(),
        args: &args,
        declined: config_dir
            .as_ref()
            .is_some_and(|d| d.join(DECLINED_FILE).exists()),
        opted_out: std::env::var_os(NO_OFFER_ENV).is_some(),
    };
    if !offer_wanted(&situation) {
        return false;
    }
    // The window may need the CPU renderer on this computer, as River's own does.
    let _ = crate::cpu_render::apply_at_startup(config_dir.as_deref());
    let this = crate::release::parse_version(env!("CARGO_PKG_VERSION")).unwrap_or(Version(0, 0, 0));
    let kind = kind_for(
        layout.exe.exists(),
        layout
            .exe
            .exists()
            .then(|| installed_version(&layout.exe))
            .flatten(),
        this,
    );
    let host = std::sync::Arc::new(Host {
        src: exe,
        layout,
        config_dir,
        version: env!("CARGO_PKG_VERSION"),
    });
    let app = river_app::self_install_app(host, kind, env!("CARGO_PKG_VERSION"));
    rune::run_windows_with(rune::RunOptions::default(), move |_| {
        [rune::WindowSpec::from_app("river-install", app)]
    });
    true
}

// ---- uninstall -----------------------------------------------------------------------------

fn message_box(text: &str, flags: u32) -> i32 {
    let (text, title) = (wide(text), wide("River"));
    // SAFETY: both strings are NUL-terminated and outlive the call; no owner window.
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), flags) }
}

fn say(text: &str) {
    message_box(text, MB_OK | MB_ICONINFORMATION);
}

/// Delete everything River put in `layout`'s folder: the program, and what the updater and
/// the installer leave beside it. Retries for a while, because this is run as the River that
/// was running there exits. The folder goes too if nothing else is in it.
fn remove_installed_files(layout: &Layout) -> Result<(), String> {
    match retry_in_use(|| std::fs::remove_file(&layout.exe)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "couldn't delete {}: {}",
                layout.exe.display(),
                explain(&e)
            ));
        }
    }
    if let Ok(entries) = std::fs::read_dir(layout.dir()) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".river-old-")
                || name.starts_with(".river-install-")
                || name.starts_with(".river-write-test-")
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    // Only if empty: `remove_dir` refuses otherwise.
    let _ = std::fs::remove_dir(layout.dir());
    Ok(())
}

/// `river.exe --uninstall [--yes]` and its internal second step. `Some(exit code)` when this
/// is one of them, `None` for any other start.
///
/// A running exe cannot delete itself, and this one is the installed `river.exe`. So the first
/// step removes the shortcut, the Apps & features entry and the start-at-login value, copies
/// itself to `%TEMP%\river-uninstall-<pid>.exe` and starts that with `--uninstall-finish`, then
/// exits. The copy waits for the installed file to be free, deletes it and the folder, and
/// deletes itself by a short `cmd` that outlives it (`MoveFileEx` with delay-until-reboot needs
/// administrator rights, which a per-user install does not have). User data (the rooms and
/// settings in River's config folder) is always kept; the confirmation says where it is.
pub fn uninstall_command() -> Option<i32> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let first = args.first()?.to_string_lossy().into_owned();
    match first.as_str() {
        UNINSTALL_FLAG => Some(uninstall(args.iter().any(|a| a == YES_FLAG))),
        FINISH_FLAG => Some(finish(args.get(1).map(PathBuf::from))),
        _ => None,
    }
}

fn uninstall(yes: bool) -> i32 {
    let Some(layout) = Layout::for_user() else {
        say("River can't find your user folders, so it can't remove itself.");
        return 1;
    };
    let config_dir = crate::host::config_local_dir();
    if config_dir.as_deref().is_some_and(single_running) {
        say(
            "River is running. Quit it from its tray icon (right-click it, then Quit River), \
             then remove it again.",
        );
        return 1;
    }
    if !yes {
        let kept = config_dir
            .as_ref()
            .map(|d| format!("\n\nYour rooms and settings stay in {}; delete that folder to remove them too.", d.display()))
            .unwrap_or_default();
        let answer = message_box(
            &format!("Remove River from this computer?{kept}"),
            MB_YESNO | MB_ICONQUESTION,
        );
        if answer != IDYES {
            return 0;
        }
    }
    for problem in unregister(&layout) {
        river_app::diag!("river: uninstall: {problem}");
    }
    crate::autostart::remove_login_item();
    let me = std::env::current_exe().unwrap_or_default();
    if !is_install_location(
        &me,
        directories::BaseDirs::new()
            .as_ref()
            .map_or(Path::new(""), |b| b.data_local_dir()),
    ) {
        // Run from somewhere else (a downloaded copy): the installed file is not this one.
        return match remove_installed_files(&layout) {
            Ok(()) => {
                if !yes {
                    say("River was removed.");
                }
                0
            }
            Err(e) => {
                say(&e);
                1
            }
        };
    }
    let helper = std::env::temp_dir().join(format!("river-uninstall-{}.exe", std::process::id()));
    let started = std::fs::copy(&me, &helper)
        .and_then(|_| start_detached(&helper, &[FINISH_FLAG.into(), layout.dir().into()]));
    match started {
        Ok(()) => {
            if !yes {
                say("River is being removed.");
            }
            0
        }
        Err(e) => {
            say(&format!(
                "River's entries were removed, but its program could not be deleted: {e}. \
                 You can delete {} yourself.",
                layout.dir().display()
            ));
            1
        }
    }
}

/// The copy of `river.exe` in `%TEMP%`: delete the installed program and the folder, then
/// itself. `dir` must be the install folder; anything else is refused, so this flag cannot be
/// used to delete another folder's `river.exe`.
fn finish(dir: Option<PathBuf>) -> i32 {
    let Some(layout) = Layout::for_user() else {
        return 1;
    };
    if dir.as_deref().map(|d| super::folded(d)) != Some(super::folded(layout.dir())) {
        return 1;
    }
    let code = i32::from(remove_installed_files(&layout).is_err());
    if let Ok(me) = std::env::current_exe() {
        let mut cmd = Command::new("cmd.exe");
        cmd.raw_arg(format!(
            "/C ping -n 3 127.0.0.1 >nul & del /f /q \"{}\"",
            me.display()
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
        let _ = cmd.spawn();
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A layout inside a temporary folder and under a registry key of this test's own, so the
    /// real Apps & features list and the real Start menu are never touched.
    fn layout(dir: &Path, name: &str) -> Layout {
        Layout {
            exe: install_dir(dir).join(EXE_NAME),
            shortcut: dir.join("Start Menu").join("River.lnk"),
            uninstall_key: format!(r"Software\Freenet\RiverTests\{name}\Uninstall\River"),
        }
    }

    fn cleanup_key(l: &Layout) {
        let _ = delete_key(&l.uninstall_key);
        let root = l.uninstall_key.trim_end_matches(r"\Uninstall\River");
        let _ = delete_key(&format!(r"{root}\Uninstall"));
        let _ = delete_key(root);
    }

    #[test]
    fn installing_copies_the_program_and_registers_it() {
        let tmp = tempfile::tempdir().unwrap();
        let l = layout(tmp.path(), "install");
        let src = tmp.path().join("river-download.exe");
        std::fs::write(&src, b"the program").unwrap();

        let warnings = install_into(&l, &src, "0.1.4").unwrap();
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(std::fs::read(&l.exe).unwrap(), b"the program");
        assert_eq!(
            read_text(&l.uninstall_key, "DisplayName").as_deref(),
            Some("River")
        );
        assert_eq!(
            read_text(&l.uninstall_key, "DisplayVersion").as_deref(),
            Some("0.1.4")
        );
        assert_eq!(
            read_text(&l.uninstall_key, "UninstallString").unwrap(),
            format!("\"{}\" --uninstall", l.exe.display())
        );
        assert!(
            l.shortcut.metadata().unwrap().len() > 0,
            "the shortcut was written"
        );
        let leftovers: Vec<_> = std::fs::read_dir(l.dir())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(
            leftovers,
            vec![OsString::from(EXE_NAME)],
            "no partial copy is left"
        );

        // Installing again over it (an upgrade) replaces the program and the entry.
        std::fs::write(&src, b"a newer program").unwrap();
        assert!(install_into(&l, &src, "0.1.5").unwrap().is_empty());
        assert_eq!(std::fs::read(&l.exe).unwrap(), b"a newer program");
        assert_eq!(
            read_text(&l.uninstall_key, "DisplayVersion").as_deref(),
            Some("0.1.5")
        );

        // Removing takes out the entry, the shortcut and the files, and is fine to repeat.
        assert!(unregister(&l).is_empty());
        remove_installed_files(&l).unwrap();
        assert!(!key_exists(&l.uninstall_key));
        assert!(!l.shortcut.exists());
        assert!(!l.exe.exists());
        assert!(!l.dir().exists(), "the empty folder goes too");
        assert!(unregister(&l).is_empty());
        remove_installed_files(&l).unwrap();
        cleanup_key(&l);
    }

    #[test]
    fn a_failed_copy_leaves_the_installed_program_as_it_was() {
        let tmp = tempfile::tempdir().unwrap();
        let l = layout(tmp.path(), "failed-copy");
        std::fs::create_dir_all(l.dir()).unwrap();
        std::fs::write(&l.exe, b"old").unwrap();
        let missing = tmp.path().join("no-such-download.exe");
        let err = copy_exe(&l, &missing).unwrap_err();
        assert!(err.contains("couldn't copy River"), "{err}");
        assert_eq!(std::fs::read(&l.exe).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(l.dir()).unwrap().count(), 1);
    }

    #[test]
    fn removing_leaves_a_folder_that_holds_something_else() {
        let tmp = tempfile::tempdir().unwrap();
        let l = layout(tmp.path(), "keeps-others");
        std::fs::create_dir_all(l.dir()).unwrap();
        std::fs::write(&l.exe, b"x").unwrap();
        std::fs::write(l.dir().join(".river-old-1-0.exe"), b"x").unwrap();
        std::fs::write(l.dir().join("notes.txt"), b"mine").unwrap();
        remove_installed_files(&l).unwrap();
        assert!(!l.exe.exists());
        assert!(!l.dir().join(".river-old-1-0.exe").exists());
        assert!(l.dir().join("notes.txt").exists());
    }
}

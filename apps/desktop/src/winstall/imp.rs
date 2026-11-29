//! The Windows half of [`super`]: the copy, the registry, the shortcut and the uninstall.

use std::ffi::OsString;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use river_app::self_install::{Installed, SelfInstallHost};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
    REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW,
};
use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO, MessageBoxW,
};

use super::{
    DECLINED_FILE, EXE_NAME, FINISH_FLAG, NO_OFFER_ENV, PUBLISHER, Situation, UNINSTALL_SUBKEY,
    Value, YES_FLAG, decline_marker, forwarded_args, install_date, install_dir, is_declined,
    is_in_dir, kind_for, offer_wanted, parse_version_output, shortcut_path, uninstall_entry,
};
use crate::release::Version;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_TIMEOUT_MS: u32 = 60_000;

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

/// `path` with links, junctions and short (8.3) names resolved, so two spellings of one place
/// compare equal. A path that does not exist yet keeps its spelling, but its nearest existing
/// parent is resolved.
fn resolved(path: &Path) -> PathBuf {
    if let Ok(p) = path.canonicalize() {
        return p;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if parent != path => resolved(parent).join(name),
        _ => path.to_path_buf(),
    }
}

/// Whether `exe` is a file in the install folder under `local_app_data`, however either is
/// spelled: both are resolved first, so a junction or short name in the user's profile path
/// (or in the install folder itself) does not make the installed copy look like it is elsewhere.
pub fn is_installed_copy(exe: &Path, local_app_data: &Path) -> bool {
    is_in_dir(&resolved(exe), &resolved(&install_dir(local_app_data)))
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

/// The cause of a failed file operation, in words, naming what is usually behind it.
fn explain(e: &std::io::Error) -> String {
    match (e.raw_os_error(), e.kind()) {
        (Some(32 | 33), _) => "the file is in use by another program.".to_owned(),
        // A running exe also answers 5 when it is replaced or deleted in place, so name that
        // first; only then the read-only folder and scanner causes.
        (Some(5), _) | (_, std::io::ErrorKind::PermissionDenied) => {
            "access was denied. River may still be running (quit it from its tray icon), or \
             the folder may be read-only, or antivirus software may be blocking River."
                .to_owned()
        }
        (_, std::io::ErrorKind::NotFound) => {
            "a file went missing while it was being copied. Antivirus software may have \
             removed it."
                .to_owned()
        }
        _ => format!("{e}."),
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
fn read_text(subkey: &str, name: &str) -> Option<String> {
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

/// Take the Mark of the Web off the file at `path`: the person chose to install it, and an
/// installed copy that kept the mark can raise a security prompt at every start. A file
/// without the stream is fine.
fn strip_mark_of_the_web(path: &Path) {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    let _ = std::fs::remove_file(PathBuf::from(stream));
}

/// A name beside `exe` for the program being moved out of the way. The updater sweeps these
/// (`.river-old-*`) at its next start.
fn aside_name(exe: &Path) -> PathBuf {
    let dir = exe.parent().unwrap_or(exe);
    (0..1000u32)
        .map(|n| dir.join(format!(".river-old-{}-{n}.exe", std::process::id())))
        .find(|p| !p.exists())
        .unwrap_or_else(|| dir.join(format!(".river-old-{}-x.exe", std::process::id())))
}

/// Put `src` in the install folder as `river.exe`. Copied beside it first, then renamed into
/// place, so a failed copy never leaves half a program where the updater and the shortcut look.
/// A program already there is renamed aside rather than overwritten: Windows allows that for
/// a running exe, which is how the updater replaces one too, so installing over a River that
/// is running works (it goes on running the old file until it is quit).
fn copy_exe(layout: &Layout, src: &Path) -> Result<(), String> {
    let dir = layout.dir();
    std::fs::create_dir_all(dir).map_err(|e| format!("couldn't create {}: {e}", dir.display()))?;
    let partial = dir.join(format!(".river-install-{}.exe", std::process::id()));
    let result = (|| {
        retry_in_use(|| std::fs::copy(src, &partial))
            .map_err(|e| format!("couldn't copy River to {}: {}", dir.display(), explain(&e)))?;
        strip_mark_of_the_web(&partial);
        let aside = layout.exe.exists().then(|| aside_name(&layout.exe));
        if let Some(aside) = &aside {
            retry_in_use(|| std::fs::rename(&layout.exe, aside)).map_err(|e| {
                format!("couldn't replace {}: {}", layout.exe.display(), explain(&e))
            })?;
        }
        if let Err(e) = retry_in_use(|| std::fs::rename(&partial, &layout.exe)) {
            if let Some(aside) = &aside {
                let _ = std::fs::rename(aside, &layout.exe);
            }
            return Err(format!(
                "couldn't put River in {}: {}",
                layout.exe.display(),
                explain(&e)
            ));
        }
        // Gone now unless the old program is still running; then the updater's sweep gets it.
        if let Some(aside) = &aside {
            let _ = std::fs::remove_file(aside);
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
}

// The date Apps & features shows, not a time anything signs.
#[allow(clippy::disallowed_methods)]
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The Apps & features entry and the Start menu shortcut for the program at `layout.exe`.
/// Each failure is returned as words and does not stop the other.
fn register(layout: &Layout, version: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let size = std::fs::metadata(&layout.exe).map_or(0, |m| m.len());
    let entry = uninstall_entry(&layout.exe, version, size, &install_date(now_unix()));
    if let Err(e) = write_values(&layout.uninstall_key, &entry) {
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

/// Keep Apps & features' version current: when the installed River starts at a version the
/// entry does not show (a self-update replaced the file), write the new one. Does nothing when
/// there is no entry (River was not installed here) or it is already right.
fn refresh_display_version(layout: &Layout, version: &str) {
    if read_text(&layout.uninstall_key, "DisplayVersion").is_some_and(|v| v != version) {
        let size = std::fs::metadata(&layout.exe).map_or(0, |m| m.len());
        let _ = write_values(
            &layout.uninstall_key,
            &[
                ("DisplayVersion", Value::Text(version.to_owned())),
                ("EstimatedSize", Value::Number(size.div_ceil(1024) as u32)),
            ],
        );
    }
}

/// Called at start by a River that is staying: if this is the installed copy, make Apps &
/// features show its version.
pub fn refresh_registration() {
    let (Ok(exe), Some(layout), Some(base)) = (
        std::env::current_exe(),
        Layout::for_user(),
        directories::BaseDirs::new(),
    ) else {
        return;
    };
    if is_installed_copy(&exe, base.data_local_dir()) {
        refresh_display_version(&layout, env!("CARGO_PKG_VERSION"));
    }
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

/// Refuse a copy of River that is not signed by Freenet: the installed copy holds its updates
/// to the signer of the copy that is running (`update/windows.rs`), so installing a copy signed
/// by anyone else would pin updates to that signer. The expected signer is the one the release
/// job checks (O and CN both [`PUBLISHER`]).
///
/// Revocation is not consulted (`authenticode::signer_of` turns it off and, after a cache-only
/// try, lets Windows fetch a missing certificate), so a computer that is offline but already
/// has Microsoft's signing root installs fine. A computer that has never seen that root and has
/// no network cannot be told apart from a signature that chains to an untrusted root, and an
/// unverifiable signer name must not be accepted, so that one case is refused with a message
/// that says what to do. Debug builds and tests are unsigned and skip this.
fn require_signed(
    signature: Result<Option<crate::update::authenticode::Signer>, String>,
) -> Result<crate::update::authenticode::Signer, String> {
    match signature {
        Ok(Some(s)) if s.organization == PUBLISHER && s.common_name == PUBLISHER => Ok(s),
        Ok(Some(s)) => Err(format!(
            "This copy of River is signed by {s}, not by {PUBLISHER}, so it can't be \
             installed. Download it again from github.com/freenet/river/releases."
        )),
        Ok(None) => Err(
            "This copy of River is not signed by its developer, so it can't be \
             installed. Download it again from github.com/freenet/river/releases."
                .into(),
        ),
        Err(e) => Err(format!(
            "River could not check that this copy is signed by its developer ({e}), so it \
             can't be installed. If this computer is offline, connect it to the internet once \
             so Windows can fetch the signing certificate, then try again."
        )),
    }
}

/// The signature check the install does, on the file at `exe`: the path is given to Windows in
/// its plain form (`C:\...`), as the updater gives it, not as `canonicalize` spells it
/// (`\\?\C:\...`).
fn check_signature(exe: &Path) -> Result<crate::update::authenticode::Signer, String> {
    require_signed(crate::update::authenticode::signer_of(&super::plain_path(
        exe,
    )))
}

/// `river.exe --check-install-signer`: run by the release job on the signed exe, so the install
/// check is exercised on a real signed file. Prints the signer; exits 0 only if the install
/// would accept this exe.
fn check_install_signer() -> i32 {
    let exe = std::env::current_exe().map(|p| resolved(&p));
    match exe
        .map_err(|e| e.to_string())
        .and_then(|e| check_signature(&e))
    {
        Ok(signer) => {
            println!("signer: {signer}");
            0
        }
        Err(e) => {
            println!("refused: {e}");
            1
        }
    }
}

/// What the install screen does for the running `river.exe`.
struct Host {
    src: PathBuf,
    layout: Layout,
    config_dir: Option<PathBuf>,
    version: &'static str,
}

impl SelfInstallHost for Host {
    fn install(&self) -> Result<Installed, String> {
        if !cfg!(debug_assertions) {
            check_signature(&self.src)?;
        }
        // Asked before the file is replaced: a River from anywhere holds the lock, and a new
        // start would only show it.
        let running = self.config_dir.as_deref().is_some_and(single_running);
        let warnings = install_into(&self.layout, &self.src, self.version)?;
        for w in &warnings {
            river_app::diag!("river: install: {w}");
        }
        crate::autostart::repoint_login_item(&self.layout.exe);
        if let Some(dir) = &self.config_dir {
            let _ = std::fs::remove_file(dir.join(DECLINED_FILE));
        }
        if running {
            return Ok(Installed::StillRunning);
        }
        // The arguments this launch had (a node address, a rendering choice) carry over.
        let args: Vec<OsString> = std::env::args_os().skip(1).collect();
        start_detached(&self.layout.exe, &forwarded_args(&args)).map_err(|e| {
            format!(
                "River was installed in {}, but starting it failed: {e}. Start it from the \
                 Start menu.",
                self.layout.dir().display()
            )
        })?;
        Ok(Installed::Started)
    }

    fn run_here(&self) {
        let marker = decline_marker(self.version, &self.src);
        // If the marker cannot be written, the start below still carries the decision.
        let _ = self.config_dir.as_ref().is_some_and(|dir| {
            std::fs::create_dir_all(dir).is_ok()
                && std::fs::write(dir.join(DECLINED_FILE), marker).is_ok()
        });
        let args: Vec<OsString> = std::env::args_os().skip(1).collect();
        let mut cmd = Command::new(&self.src);
        cmd.args(forwarded_args(&args))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_PROCESS);
        cmd.env(NO_OFFER_ENV, "1");
        crate::cpu_render::keep_sentinel_out(&mut cmd);
        if let Err(e) = cmd.spawn() {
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
    let (Some(layout), Some(base)) = (Layout::for_user(), directories::BaseDirs::new()) else {
        return false;
    };
    // The same spelling for the running exe and the install folder (see `is_installed_copy`):
    // the folder's own resolved form goes in as the base of the comparison.
    let exe = resolved(&exe);
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let config_dir = crate::host::config_local_dir();
    let version = env!("CARGO_PKG_VERSION");
    let marker = config_dir
        .as_ref()
        .and_then(|d| std::fs::read_to_string(d.join(DECLINED_FILE)).ok());
    let installed_folder = resolved(&install_dir(base.data_local_dir()));
    let situation = Situation {
        exe: &exe,
        // `install_dir` of this is the resolved folder.
        local_app_data: installed_folder
            .parent()
            .and_then(Path::parent)
            .unwrap_or(base.data_local_dir()),
        args: &args,
        declined: is_declined(marker.as_deref(), version, &exe),
        opted_out: std::env::var_os(NO_OFFER_ENV).is_some(),
    };
    if !offer_wanted(&situation) || is_in_dir(&exe, &installed_folder) {
        return false;
    }
    // The window may need the CPU renderer on this computer, as River's own does.
    let _ = crate::cpu_render::apply_at_startup(config_dir.as_deref());
    let this = crate::release::parse_version(version).unwrap_or(Version(0, 0, 0));
    let present = layout.exe.exists();
    let kind = kind_for(
        present,
        present.then(|| installed_version(&layout.exe)).flatten(),
        this,
    );
    let host = std::sync::Arc::new(Host {
        src: exe,
        layout,
        config_dir,
        version,
    });
    let app = river_app::self_install_app(host, kind, version);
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

/// Delete the installed program, then what the updater and the installer leave beside it, then
/// the folder if nothing else is in it. Retries for a while for a program that is only just
/// exiting. An error means the program is still there.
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

/// What a finished removal still leaves behind, as words for the person.
fn leftovers(layout: &Layout, problems: &[String]) -> Vec<String> {
    let mut left: Vec<String> = problems.to_vec();
    if layout.dir().exists() {
        left.push(format!(
            "the folder {} still holds other files; delete it yourself if you do not need them",
            layout.dir().display()
        ));
    }
    left
}

/// Remove an install: the files first, then, only if they are gone, the shortcut, the
/// Apps & features entry, the start-at-login value (when it starts this install) and the
/// decline marker. If the files cannot be deleted, nothing else is touched, so the entry
/// that removes River is still there to try again. User data is never touched.
/// `Ok` carries what could not be removed after the program itself was (the entry, the
/// shortcut, the folder), for the caller to tell the person.
fn remove_install(layout: &Layout, config_dir: Option<&Path>) -> Result<Vec<String>, String> {
    remove_installed_files(layout)?;
    let problems = unregister(layout);
    for problem in &problems {
        river_app::diag!("river: uninstall: {problem}");
    }
    crate::autostart::remove_login_item_naming(&layout.exe);
    if let Some(dir) = config_dir {
        let _ = std::fs::remove_file(dir.join(DECLINED_FILE));
    }
    Ok(leftovers(layout, &problems))
}

/// What to tell the person after a removal that deleted the program: "removed" only when
/// nothing was left over.
fn removed_words(config_dir: Option<&Path>, left: &[String]) -> String {
    let data = config_dir
        .map(|d| {
            format!(
                " Your rooms and settings are still in {}; delete that folder to remove them \
                 too.",
                d.display()
            )
        })
        .unwrap_or_default();
    if left.is_empty() {
        format!("River was removed.{data}")
    } else {
        format!(
            "River's program was removed, but not everything: {}.{data}",
            left.join("; ")
        )
    }
}

/// `river.exe --uninstall [--yes]` and its internal second step. `Some(exit code)` when this
/// is one of them, `None` for any other start.
///
/// A running exe cannot delete itself, and this one is the installed `river.exe`. So after
/// the question (and before anything is removed) the first step starts a copy of itself from
/// `%TEMP%` with `--uninstall-finish <folder> <pid>` and exits at once. The copy waits for this
/// process to be gone, then removes the install (see [`remove_install`]: files first). The copy
/// cannot delete itself (see [`start_finisher`]); the next uninstall sweeps it. No `cmd`, and no
/// administrator rights (`MoveFileEx` delay-until-reboot needs them). User data (the rooms and settings in River's config folder) is always kept.
pub fn uninstall_command() -> Option<i32> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match super::parse_command(&args)? {
        super::Cli::Uninstall { yes } => Some(uninstall(yes)),
        super::Cli::Finish => Some(finish(&args[1..])),
        super::Cli::CheckSigner => Some(check_install_signer()),
    }
}

fn uninstall(yes: bool) -> i32 {
    let (Some(layout), Some(base)) = (Layout::for_user(), directories::BaseDirs::new()) else {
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
            .map(|d| {
                format!(
                    "\n\nYour rooms and settings stay in {}; delete that folder to remove them \
                     too.",
                    d.display()
                )
            })
            .unwrap_or_default();
        let answer = message_box(
            &format!("Remove River from this computer?{kept}"),
            MB_YESNO | MB_ICONQUESTION,
        );
        if answer != IDYES {
            return 0;
        }
    }
    let me = std::env::current_exe().unwrap_or_default();
    if !is_installed_copy(&me, base.data_local_dir()) {
        // Run from somewhere else (a downloaded copy): the installed file is not this one.
        return match remove_install(&layout, config_dir.as_deref()) {
            Ok(left) => {
                if !yes || !left.is_empty() {
                    say(&removed_words(config_dir.as_deref(), &left));
                }
                i32::from(!left.is_empty())
            }
            Err(e) => {
                say(&format!(
                    "{e} River was not removed; it is still listed in Apps & features."
                ));
                1
            }
        };
    }
    match start_finisher(&me, layout.dir(), yes) {
        Ok(()) => 0,
        Err(e) => {
            // The helper cannot start (a policy such as AppLocker can block %TEMP%), so this
            // running exe cannot be deleted. Take River out of the places that launch or list
            // it, leave the program file, and say which folder to delete. Not a success.
            let problems = unregister(&layout);
            for problem in &problems {
                river_app::diag!("river: uninstall: {problem}");
            }
            crate::autostart::remove_login_item_naming(&layout.exe);
            if let Some(dir) = config_dir.as_deref() {
                let _ = std::fs::remove_file(dir.join(DECLINED_FILE));
            }
            let also = if problems.is_empty() {
                String::new()
            } else {
                format!(" Also not removed: {}.", problems.join("; "))
            };
            say(&format!(
                "River could not start its uninstaller ({e}), so its program file is still \
                 there. It is no longer in the Start menu or Apps & features. To finish, quit \
                 River and delete the folder {}.{also}",
                layout.dir().display()
            ));
            1
        }
    }
}

/// Start a copy of `me` in `%TEMP%` that finishes the uninstall once this process has exited.
///
/// The copy cannot delete itself while it runs, and marking it delete-on-close does not help:
/// Windows cannot delete a file whose image is mapped by a running process, and does not retry
/// when that process ends (a release CI run showed the file left behind). So the copy stays in
/// `%TEMP%`, and [`sweep_old_helpers`] removes earlier ones at the next uninstall.
fn start_finisher(me: &Path, dir: &Path, quiet: bool) -> std::io::Result<()> {
    let temp = std::env::temp_dir();
    sweep_old_helpers(&temp);
    let helper = temp.join(format!("{HELPER_PREFIX}{}.exe", std::process::id()));
    std::fs::copy(me, &helper)?;
    let mut args: Vec<OsString> = vec![
        FINISH_FLAG.into(),
        dir.into(),
        std::process::id().to_string().into(),
    ];
    if quiet {
        args.push(YES_FLAG.into());
    }
    let started = start_detached(&helper, &args);
    if started.is_err() {
        let _ = std::fs::remove_file(&helper);
    }
    started
}

const HELPER_PREFIX: &str = "river-uninstall-";

/// Delete the uninstall helpers earlier runs left in `temp`. One that is still running cannot
/// be deleted and stays.
fn sweep_old_helpers(temp: &Path) {
    let Ok(entries) = std::fs::read_dir(temp) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.starts_with(HELPER_PREFIX) && name.ends_with(".exe") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Wait for process `pid` to exit, up to a minute. A process that is already gone (or one that
/// cannot be opened) is not waited for.
fn wait_for_exit(pid: u32) {
    // SAFETY: plain calls; the handle is closed once, only if it was opened.
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if !handle.is_null() {
            WaitForSingleObject(handle, WAIT_TIMEOUT_MS);
            CloseHandle(handle);
        }
    }
}

/// The copy in `%TEMP%`: `--uninstall-finish <install folder> <pid of the uninstall> [--yes]`.
/// `dir` must be the install folder; anything else is refused, so this flag cannot be used
/// to delete another folder's `river.exe`.
fn finish(args: &[OsString]) -> i32 {
    let (Some(layout), Some(dir), Some(pid)) = (
        Layout::for_user(),
        args.first().map(PathBuf::from),
        args.get(1)
            .and_then(|a| a.to_string_lossy().parse::<u32>().ok()),
    ) else {
        return 1;
    };
    let quiet = args.iter().any(|a| a == YES_FLAG);
    if super::folded(&dir) != super::folded(layout.dir()) {
        return 1;
    }
    wait_for_exit(pid);
    let config_dir = crate::host::config_local_dir();
    if config_dir.as_deref().is_some_and(single_running) {
        say(
            "River is running. Quit it from its tray icon (right-click it, then Quit River), \
             then remove it again.",
        );
        return 1;
    }
    // Earlier helpers (this run's own cannot be deleted while it runs).
    sweep_old_helpers(&std::env::temp_dir());
    match remove_install(&layout, config_dir.as_deref()) {
        Ok(left) => {
            if !quiet || !left.is_empty() {
                say(&removed_words(config_dir.as_deref(), &left));
            }
            i32::from(!left.is_empty())
        }
        Err(e) => {
            say(&format!(
                "{e} River was not removed, and it is still listed in Apps & features. Quit \
                 anything using it and remove it from there again."
            ));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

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
        assert!(read_text(&l.uninstall_key, "InstallDate").is_some_and(|d| d.len() == 8));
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

        // Removing takes out the files, then the entry and the shortcut, and is fine to repeat.
        assert!(remove_install(&l, None).unwrap().is_empty());
        assert!(!key_exists(&l.uninstall_key));
        assert!(!l.shortcut.exists());
        assert!(!l.exe.exists());
        assert!(!l.dir().exists(), "the empty folder goes too");
        remove_install(&l, None).unwrap();
        cleanup_key(&l);
    }

    #[test]
    fn installing_over_a_running_program_moves_it_aside_instead_of_refusing() {
        let tmp = tempfile::tempdir().unwrap();
        let l = layout(tmp.path(), "over-running");
        std::fs::create_dir_all(l.dir()).unwrap();
        let src = tmp.path().join("new.exe");
        std::fs::write(&src, b"new").unwrap();
        // A real running program in the install folder: ping.exe, which ends on its own.
        let ping = Path::new(&std::env::var_os("SystemRoot").unwrap()).join(r"System32\PING.EXE");
        std::fs::copy(&ping, &l.exe).unwrap();
        let mut running = Command::new(&l.exe)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        let result = copy_exe(&l, &src);
        let _ = running.kill();
        let _ = running.wait();
        result.unwrap();
        assert_eq!(std::fs::read(&l.exe).unwrap(), b"new");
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
    fn the_copy_loses_the_mark_of_the_web() {
        let tmp = tempfile::tempdir().unwrap();
        let l = layout(tmp.path(), "motw");
        let src = tmp.path().join("downloaded.exe");
        std::fs::write(&src, b"x").unwrap();
        let mut stream = src.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        std::fs::write(&stream, "[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
        copy_exe(&l, &src).unwrap();
        let mut installed = l.exe.as_os_str().to_owned();
        installed.push(":Zone.Identifier");
        assert!(
            std::fs::read(&installed).is_err(),
            "the installed copy has no Zone.Identifier stream"
        );
        remove_install(&l, None).unwrap();
        cleanup_key(&l);
    }

    #[test]
    fn removing_files_that_cannot_be_deleted_keeps_the_entry_that_removes_them() {
        let tmp = tempfile::tempdir().unwrap();
        let l = layout(tmp.path(), "undeletable");
        let src = tmp.path().join("river-download.exe");
        std::fs::write(&src, b"x").unwrap();
        install_into(&l, &src, "0.1.4").unwrap();
        // Held without delete sharing, as a program that is still running is.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1)
            .open(&l.exe)
            .unwrap();
        let err = remove_install(&l, None).unwrap_err();
        assert!(err.contains("couldn't delete"), "{err}");
        assert!(key_exists(&l.uninstall_key), "the entry is kept");
        assert!(l.shortcut.exists(), "so is the shortcut");
        drop(held);
        remove_install(&l, None).unwrap();
        assert!(!key_exists(&l.uninstall_key));
        cleanup_key(&l);
    }

    #[test]
    fn removing_leaves_a_folder_that_holds_something_else() {
        let tmp = tempfile::tempdir().unwrap();
        let l = layout(tmp.path(), "keeps-others");
        std::fs::create_dir_all(l.dir()).unwrap();
        std::fs::write(&l.exe, b"x").unwrap();
        std::fs::write(l.dir().join(".river-old-1-0.exe"), b"x").unwrap();
        std::fs::write(l.dir().join("notes.txt"), b"mine").unwrap();
        remove_install(&l, None).unwrap();
        assert!(!l.exe.exists());
        assert!(!l.dir().join(".river-old-1-0.exe").exists());
        assert!(l.dir().join("notes.txt").exists());
    }

    #[test]
    fn uninstalling_clears_the_decline_marker_so_a_new_download_is_offered() {
        let tmp = tempfile::tempdir().unwrap();
        let l = layout(tmp.path(), "marker");
        let config = tmp.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join(DECLINED_FILE), "0.1.4\nx\n").unwrap();
        remove_install(&l, Some(&config)).unwrap();
        assert!(!config.join(DECLINED_FILE).exists());
        cleanup_key(&l);
    }

    #[test]
    fn apps_and_features_follows_the_version_that_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let l = layout(tmp.path(), "refresh");
        // No entry: nothing is created.
        refresh_display_version(&l, "0.1.9");
        assert!(!key_exists(&l.uninstall_key));
        let src = tmp.path().join("river-download.exe");
        std::fs::write(&src, b"x").unwrap();
        install_into(&l, &src, "0.1.4").unwrap();
        refresh_display_version(&l, "0.1.9");
        assert_eq!(
            read_text(&l.uninstall_key, "DisplayVersion").as_deref(),
            Some("0.1.9")
        );
        assert_eq!(
            read_text(&l.uninstall_key, "DisplayName").as_deref(),
            Some("River")
        );
        remove_install(&l, None).unwrap();
        cleanup_key(&l);
    }

    #[test]
    fn an_unsigned_copy_is_refused() {
        assert!(require_signed(Ok(None)).unwrap_err().contains("not signed"));
        assert!(require_signed(Err("x".into())).is_err());
        let signer = crate::update::authenticode::Signer {
            organization: "Freenet Project Inc".into(),
            common_name: "Freenet Project Inc".into(),
        };
        assert!(require_signed(Ok(Some(signer))).is_ok());
    }

    #[test]
    fn the_install_folder_is_found_through_a_junction_and_a_short_name() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real-local");
        let exe = install_dir(&real).join(EXE_NAME);
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"x").unwrap();
        // The profile path reached through a junction (what a redirected profile looks like).
        let link = tmp.path().join("linked-local");
        let made = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        // The running exe is seen by its real path; the expected folder by the junction.
        assert!(is_installed_copy(&exe, &link));
        // And the other way round.
        assert!(is_installed_copy(&install_dir(&link).join(EXE_NAME), &real));
        // A different folder is still not it.
        assert!(!is_installed_copy(&tmp.path().join("river.exe"), &real));
        // Differently-cased spelling of the same folder.
        let upper = PathBuf::from(exe.to_string_lossy().to_uppercase());
        assert!(is_installed_copy(&upper, &real));
    }

    #[test]
    fn old_uninstall_helpers_are_swept_and_a_running_one_is_left() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("river-uninstall-111.exe");
        let other = tmp.path().join("something-else.exe");
        std::fs::write(&old, b"x").unwrap();
        std::fs::write(&other, b"x").unwrap();
        // A real running program standing in for a helper that is still going.
        let ping = Path::new(&std::env::var_os("SystemRoot").unwrap()).join(r"System32\PING.EXE");
        let running = tmp.path().join("river-uninstall-222.exe");
        std::fs::copy(&ping, &running).unwrap();
        let mut child = Command::new(&running)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        sweep_old_helpers(tmp.path());
        let _ = child.kill();
        let _ = child.wait();
        assert!(!old.exists(), "a finished helper is deleted");
        assert!(other.exists(), "other files are not touched");
        assert!(running.exists(), "a running helper cannot be deleted");
    }
}

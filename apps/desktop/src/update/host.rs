//! Connects the updater to the app: implements [`river_app::UpdateHost`] on an [`Updater`], and
//! the two calls `main` makes (at start, and once the window is running).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use river_app::{KeyRecord, UpdateCheck, UpdateHost, UpdateInfo, UpdateSupport};

use super::keyrecord;
use super::manifest::Offer;
use super::platform::Installer;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
use super::platform::Unsupported;
use super::{
    CheckResult, CompiledKeys, Config, HANDSHAKE_ENV, HANDSHAKE_TIMEOUT, Support, Updater,
};
use crate::release::{Version, parse_version};

/// Overrides [`super::MANIFEST_URL`] (tests, staging). The signatures are still checked
/// against the compiled-in keys, so this cannot point River at a build they did not sign.
#[cfg(any(debug_assertions, feature = "test-hooks"))]
pub const MANIFEST_URL_ENV: &str = "RIVER_UPDATE_MANIFEST_URL";
/// The same override as a flag: `--update-manifest-url=URL`.
#[cfg(any(debug_assertions, feature = "test-hooks"))]
pub const MANIFEST_URL_FLAG: &str = "--update-manifest-url=";

pub struct DesktopUpdate {
    updater: Updater,
}

fn installer() -> Arc<dyn Installer> {
    #[cfg(target_os = "linux")]
    {
        Arc::new(super::linux::LinuxInstaller::for_current_exe())
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(super::macos::MacInstaller::for_current_exe())
    }
    #[cfg(windows)]
    {
        Arc::new(super::windows::WindowsInstaller::for_current_exe())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Arc::new(Unsupported {
            os: std::env::consts::OS,
        })
    }
}

/// The manifest URL override exists only in debug and `test-hooks` builds, so a release build
/// cannot be pointed anywhere else (the signature would still have to verify, but there is no
/// reason to offer the switch, and `allow_loopback_http` goes with it).
#[cfg(any(debug_assertions, feature = "test-hooks"))]
fn manifest_override() -> Option<String> {
    std::env::args()
        .find_map(|a| a.strip_prefix(MANIFEST_URL_FLAG).map(str::to_owned))
        .or_else(|| std::env::var(MANIFEST_URL_ENV).ok())
        .filter(|u| !u.is_empty())
}

#[cfg(not(any(debug_assertions, feature = "test-hooks")))]
fn manifest_override() -> Option<String> {
    None
}

/// The shipped trust anchor for the update-key record. A file that does not parse is a build
/// error caught by a test; if it ever happens anyway, no record is read and the compiled-in key
/// stands, which is what a build without this feature does.
fn keyrecord_authority() -> Option<keyrecord::Authority> {
    keyrecord::Authority::shipped()
        .inspect_err(|e| river_app::diag!("River: not reading the update-key record: {e}"))
        .ok()
}

impl DesktopUpdate {
    /// The updater for the running app, or `None` when there is nowhere to keep its state.
    pub fn new() -> Option<Arc<DesktopUpdate>> {
        let data_dir = directories::ProjectDirs::from("", "Freenet", "River")?
            .data_local_dir()
            .to_owned();
        let running = parse_version(env!("CARGO_PKG_VERSION")).ok()?;
        let over = manifest_override();
        let allow_override = over.is_some();
        let cfg = Config {
            allow_loopback_http: over.is_some(),
            manifest_url: over.unwrap_or_else(|| super::MANIFEST_URL.to_string()),
            keys: CompiledKeys::shipped(),
            data_dir,
            running,
            channel: super::CHANNEL.to_string(),
            clock: Config::system_clock(),
            handshake_timeout: HANDSHAKE_TIMEOUT,
            floor: super::build_floor(),
            retry_delay: Duration::from_secs(30),
            // A build pointed at a local update server (debug and test-hooks only) signs with a
            // throwaway key that has nothing to do with the real record, so it reads none.
            key_authority: if allow_override {
                None
            } else {
                keyrecord_authority()
            },
        };
        let updater = Updater::new(cfg, installer());
        // So the swap guard knows what is installed however early an update is applied.
        updater.remember_install_in_background();
        Some(Arc::new(DesktopUpdate { updater }))
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn with_parts(updater: Updater) -> DesktopUpdate {
        DesktopUpdate { updater }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn restart_without_exiting(&self, args: &[OsString]) -> Result<(), String> {
        self.restart_and_release(args)
    }

    /// Whether this process was started by an updater that is waiting for it.
    fn handshake() -> Option<PathBuf> {
        std::env::var_os(HANDSHAKE_ENV).map(PathBuf::from)
    }

    /// Install the downloaded version and start it with `args`, and let go of the apply lock
    /// before returning. `Ok` means the new one has confirmed it started.
    ///
    /// The single-instance lock is handed over for the launch (the new version must be the
    /// only River, or it would ask this one to show its window and exit unconfirmed) and
    /// taken back when the launch fails, so this River stays the only one.
    fn restart_and_release(&self, args: &[OsString]) -> Result<(), String> {
        let applied = self.updater.apply()?;
        let launched = hand_over_instance(|| self.updater.launch(&applied, args));
        drop(applied);
        launched
    }

    /// Install the downloaded version and start it with `args`; exits this process once the
    /// new one has confirmed it started (the lock is released first).
    fn restart_with(&self, args: &[OsString]) -> Result<(), String> {
        self.restart_and_release(args)?;
        // On a worker thread: the UI thread takes the tray icon off the bar first.
        crate::tray::remove_before_exit();
        std::process::exit(0);
    }

    /// Call first thing in `main`. A binary that was swapped in and keeps failing to start
    /// rolls itself back here and starts the previous one in its place.
    pub fn on_start(&self) {
        if let Some(previous) = self.updater.on_start(Self::handshake().is_some()) {
            restart_into(&previous);
        }
    }

    /// This launch found another River running and is about to leave (it has asked that one to
    /// show its window). A launch an updater is waiting for (`handshake`) releases the updater
    /// before it goes: the updater would otherwise read the early exit as a failed start and
    /// roll the update back. That is all it does. Probation is left alone, since this binary
    /// opened no window and reached no node, and `on_start` is never called for it.
    pub fn second_launch(&self, handshake: Option<&Path>) {
        self.updater.signal_started(handshake);
    }

    /// [`second_launch`](Self::second_launch) for this process.
    pub fn second_launch_here(&self) {
        self.second_launch(Self::handshake().as_deref());
    }

    /// The window closed normally.
    pub fn clean_exit(&self, ran: Duration) {
        self.updater.clean_exit(ran);
    }
}

/// Run `start`, which starts a replacement River, with the single-instance lock let go of;
/// take it back if `start` fails.
fn hand_over_instance<T>(start: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    crate::single::release_current();
    let started = start();
    if started.is_err() {
        crate::single::reacquire_current();
    }
    started
}

/// Replace this process with `path`. Only returns if that fails.
fn restart_into(path: &std::path::Path) {
    #[cfg(unix)]
    {
        // The lock is not carried over an exec (the file is close-on-exec) but is let go of
        // explicitly, and taken back if the exec fails.
        let failed = hand_over_instance(|| {
            // The previous build starts its own log, and a failed exec leaves our stderr as it
            // was: see `log::exec_with_child_stderr`.
            Err::<(), String>(
                crate::log::exec_with_child_stderr(
                    std::process::Command::new(path).args(std::env::args_os().skip(1)),
                )
                .to_string(),
            )
        });
        let Err(err) = failed else { return };
        river_app::diag!(
            "River: couldn't start the previous version {}: {err}",
            path.display()
        );
    }
    #[cfg(not(unix))]
    {
        // No exec on Windows: start the previous build, then leave. Null standard handles: a
        // release build has none to pass on, and inheriting invalid ones makes the spawn fail
        // (see bug-prevention-patterns, `Command::spawn` after `FreeConsole`). The new River
        // sets up its own log.
        use std::process::{Command, Stdio};
        let started = hand_over_instance(|| {
            let mut cmd = Command::new(path);
            // The previous build runs from River's data folder, not the install folder: it must
            // not meet the Windows install screen (winstall).
            cmd.args(std::env::args_os().skip(1))
                .env(crate::winstall::NO_OFFER_ENV, "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            crate::cpu_render::keep_sentinel_out(&mut cmd);
            cmd.spawn().map_err(|e| e.to_string())
        });
        match started {
            Ok(_) => {
                // No tray yet at start; this is a no-op there, and keeps every exit alike.
                crate::tray::remove_before_exit();
                std::process::exit(0)
            }
            Err(err) => river_app::diag!(
                "River: couldn't start the previous version {}: {err}",
                path.display()
            ),
        }
    }
}

/// The arguments to start the new version with: this run's, without `--background`, so a River
/// the person opened (from the tray, say) does not come back hidden.
pub(crate) fn restart_args(args: impl Iterator<Item = OsString>) -> Vec<OsString> {
    // `--cpu-render` is for one run: it is not carried into the new version.
    args.filter(|a| a != crate::autostart::BACKGROUND_FLAG && a != crate::cpu_render::FLAG)
        .collect()
}

fn info(offer: &Offer) -> UpdateInfo {
    UpdateInfo {
        version: offer.version.to_string(),
        notes: offer.notes.clone(),
        size: offer.artifact.size,
        required: offer.required,
    }
}

impl UpdateHost for DesktopUpdate {
    fn version(&self) -> String {
        self.updater.running().to_string()
    }

    fn support(&self) -> UpdateSupport {
        if !self.updater.has_keys() {
            return UpdateSupport::Unavailable(
                "This build of River has no update key, so it cannot check for updates. \
                 Download new versions from freenet.org/river."
                    .into(),
            );
        }
        match self.updater.support() {
            Support::Replaceable { .. } => UpdateSupport::Automatic,
            Support::External(why) => UpdateSupport::External(why),
            Support::Unsupported(why) => UpdateSupport::Unavailable(why),
        }
    }

    fn staged(&self) -> Option<String> {
        self.updater
            .staged_version()
            .map(|v: Version| v.to_string())
    }

    /// Tells a waiting updater this version started, and ends probation.
    fn confirm_started(&self) {
        self.updater.confirm_started(Self::handshake().as_deref());
    }

    fn take_notice(&self) -> Option<String> {
        self.updater.take_notice()
    }

    fn key_record_id(&self) -> Option<[u8; 32]> {
        self.updater.key_record_id()
    }

    fn check(&self, record: KeyRecord) -> Result<UpdateCheck, String> {
        Ok(match self.updater.check(&record)? {
            CheckResult::UpToDate => UpdateCheck::UpToDate,
            CheckResult::Available(offer) => UpdateCheck::Available(info(&offer)),
        })
    }

    fn download(&self, progress: &mut dyn FnMut(u64, u64)) -> Result<String, String> {
        self.updater.download(progress).map(|v| v.to_string())
    }

    fn restart(&self) -> Result<(), String> {
        self.restart_with(&restart_args(std::env::args_os().skip(1)))
    }
}

/// What `--self-update` reads the update-key record with: the grant the app saved for the node
/// it would use. `None` without a config directory; a grant that was never saved makes the
/// source answer `Unavailable`, and the check then goes on with the record an earlier run kept.
fn cli_record_source() -> Option<Arc<dyn river_app::KeyRecordSource>> {
    let dir = crate::host::config_local_dir()?;
    let startup = river_app::address::NodeChoice::startup(std::env::args_os(), Some(&dir));
    Some(Arc::new(river_app::update::NodeRecordSource::saved(
        dir,
        startup.choice.address.authority(),
        startup.choice.is_existing_node(),
    )))
}

/// Check for an update the way the app does: read the update-key record from the node first.
pub(crate) fn cli_check(
    u: &DesktopUpdate,
    source: Option<Arc<dyn river_app::KeyRecordSource>>,
) -> Result<UpdateCheck, String> {
    let record = river_app::update::fetch_key_record(
        u,
        source,
        Duration::from_secs(5),
        Duration::from_secs(2),
    );
    u.check(record)
}

/// `river --self-update`: check, download, verify, install and start the new version, once,
/// with no window. Exits 0 when the new version started (this process exits as it does),
/// 10 when already current, 11 when this copy is not River's to replace, 1 on any refusal
/// or failure (the installed River is then unchanged or rolled back). For scripts and the
/// end-to-end test; the app does the same on its own schedule.
pub fn run_cli() -> i32 {
    let Some(u) = DesktopUpdate::new() else {
        river_app::diag!("river: no place to keep update state");
        return 1;
    };
    println!("river {}: checking for an update", u.version());
    match cli_check(&u, cli_record_source()) {
        Err(e) => {
            river_app::diag!("river: update refused: {e}");
            1
        }
        Ok(UpdateCheck::UpToDate) => {
            println!("river: up to date");
            10
        }
        Ok(UpdateCheck::Available(info)) => {
            println!("river: {} is available", info.version);
            if u.support() != UpdateSupport::Automatic {
                println!(
                    "river: this copy is not updated by River: {:?}",
                    u.support()
                );
                return 11;
            }
            if let Err(e) = u.download(&mut |_, _| {}) {
                river_app::diag!("river: update refused: {e}");
                return 1;
            }
            println!("river: downloaded and verified {}", info.version);
            // No arguments: the new River opens its window, not another update run.
            match u.restart_with(&[]) {
                Err(e) => {
                    river_app::diag!("river: update failed: {e}");
                    1
                }
                Ok(()) => 0,
            }
        }
    }
}

/// `river --update-status`: print the key sets this build verifies updates with, as hex. Exit 0
/// when it has both, 12 when either is missing or unusable. The release workflow runs this on the
/// binary it built and compares the sets with the committed files, so a build cannot ship that
/// silently cannot update.
pub fn print_status() -> i32 {
    let keys = CompiledKeys::shipped();
    let complete = keys.release.is_some() && keys.recovery.is_some();
    println!(
        "update keys: {}",
        if complete {
            "configured"
        } else {
            "MISSING (this build cannot update itself as a release must)"
        }
    );
    let hex = |set: Option<freenet_crypto::VerifyingKeySet>| {
        set.map_or_else(|| "none".to_string(), |s| hex::encode(s.to_bytes()))
    };
    println!("release key set: {}", hex(keys.release));
    println!("recovery key set: {}", hex(keys.recovery));
    if complete { 0 } else { 12 }
}

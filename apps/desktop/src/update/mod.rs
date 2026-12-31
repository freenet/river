//! River's self-update: find a newer signed build, download it, verify it, swap it in, start
//! it, and put the old one back if the new one does not come up.
//!
//! # Trust
//!
//! The only things trusted are two sets of public keys compiled in ([`CompiledKeys`]): the
//! release keys, until a record (below) names others, and the offline recovery keys. One whole
//! set must have signed, with both Ed25519 and ML-DSA-87, so forging an update takes breaking
//! both; [`keys`] says why there are two of each. The server (any host, any redirect, a hijacked
//! DNS name) can only offer bytes that either verify against those keys or are refused. In
//! order, before the installed binary is touched:
//!
//! 0. The build must have keys: every entry point refuses one that has none
//!    ([`Updater::has_keys`]), so an unconfigured build cannot update whatever the server says.
//! 1. The manifest's signatures ([`manifest::verify_and_parse`]), then its rules: channel,
//!    expiry, sequence replay, version rollback ([`manifest::evaluate`]).
//! 2. The artifact's exact size and SHA-256, both from the signed manifest, while it downloads
//!    into River's own data directory ([`Updater::download`]).
//! 3. At apply time, the stored manifest's signature and rules again, and the stored artifact's
//!    hash again ([`Updater::apply`]): a file left on disk by an earlier run is not trusted
//!    for having been checked then.
//! 4. On macOS and Windows, the unpacked build must be signed by the same developer as the
//!    running one (Developer ID team and identifier; Authenticode organization), checked
//!    before it first runs. Then the binary must run and report the manifest's version
//!    ([`platform::Installer::prepare`]).
//!
//! # The two records (key rotation and revocation, freenet/river#927 and #1161)
//!
//! | | Pointer record ([`keyrecord`]) | Update-keys record ([`keys::KeysRecord`]) |
//! |---|---|---|
//! | Read from | the Freenet node | `manifest.json.keys`, beside the manifest |
//! | Signed by | the authority key: Ed25519 alone | the recovery keys: Ed25519 and ML-DSA-87 |
//! | Can | replace the Ed25519 release key, or withdraw the release keys | replace the whole release key set, or withdraw it |
//!
//! Both carry a version on one shared line, and so does the build (`keys_version`): a record
//! older than the build's keys counts for nothing, and the newer record decides the Ed25519 key
//! ([`Updater::release_keys`]). Neither touches the recovery keys, so a manifest they sign is
//! accepted even after a withdrawal, a forged one included. Replacing the Ed25519 key alone
//! already shuts out a thief who holds both release keys, because he then has only half a set,
//! and that record does not depend on freenet.org. What it cannot do is replace a broken or
//! leaked ML-DSA key against someone who can also forge Ed25519; that takes the second record.
//! Whoever controls the update address can hide the second record from an install that has not
//! seen it yet, but one that has keeps it. (Pointer records with room for these signatures are
//! freenet/freenet-migrate#56; the second record can then be read from the node too.)
//!
//! The rest of this section is about the pointer record; "key" in it means the Ed25519 release
//! key. If the signing key leaks, an attacker who can also serve files from the update address could
//! offer a build the key signed. So a build that can reach the Freenet node it already requires
//! reads a small record before each check, and trusts the key that record names.
//!
//! The record is a freenet-migrate pointer record at a fixed address derived from
//! `update-authority.toml` (authority key and app id `river-desktop-update-key`): 100 bytes,
//! signed by the authority key (a dedicated offline key, neither River's author key nor the update-signing key), carrying a
//! version that only rises and, as its payload, the trusted update-signing public key. An
//! all-zero payload is a tombstone. [`keyrecord`] judges it with [`freenet_migrate::PointerResolver`],
//! seeded with the higher of two floors: the record the last check kept in the state file
//! (`key_record`, the raw bytes, verified again on every load, so a file someone else wrote
//! cannot name a key) and the record the release pinned in `update-authority.toml`
//! (`pinned_record`, checked when the build starts), so a fresh install cannot adopt a record
//! older than the one its build knew. The key in force is [`Updater::key`], and check, download
//! (which verifies the cached offer again) and the second look at apply time all use it, so a
//! build staged under a key revoked since is refused at restart. Before each check, both the
//! app and `river --self-update` read the record from the node with the app's saved grant.
//!
//! | What the node gave | Effect |
//! |---|---|
//! | Verified record above the kept/pinned one, naming a usable key | That key is trusted from now on; the record is kept. |
//! | Verified tombstone above the kept/pinned one | No key is trusted: every check, download and apply is refused ([`keys::WITHDRAWN`]) unless the recovery keys signed the manifest. Only a record with a higher version, signed by the authority key, lifts it. |
//! | Older record, or the kept one again | Ignored: the kept record stands. A node holding no copy yet can serve an older record, so this is routine. |
//! | Competing record at the kept version | The lower key wins, as on the network; the higher is ignored. |
//! | Record signed by another key, for another app id, malformed, or naming a weak, non-canonical or all-zero key | Ignored. All zero is the tombstone encoding, so it withdraws; it is never adopted as a key. |
//! | Absent, unreachable, no grant yet, or no answer within a few seconds | Ignored: the check goes on with the key the kept (or pinned) record names, or the compiled-in key if there is none. |
//! | Kept record that no longer verifies (file damaged or edited) | A build that pins a record falls back to the pin (deleting the file would do the same, and refusing would stop every install if the authority or app id ever changed). A build with no pin trusts nobody ([`keyrecord::DAMAGED`]), neither the compiled-in key nor the file's, until any genuine served record replaces it. |
//!
//! What it cannot do:
//! - Undo an update that is already installed.
//! - Act on a build that has never seen the record and cannot reach its node: a fresh install
//!   offline trusts its compiled-in key (the newest one, if its release pinned the record).
//!   This is the behaviour #927 chose.
//! - Survive deleting `update-state.json` (in River's data folder; reinstalling or updating
//!   River does NOT remove it, only deleting it by hand or removing the data folder does). That
//!   forgets every kept record, and the highest manifest sequence and version too; the build
//!   then starts again from its pin (or compiled-in key) and learns the record at its next
//!   check if it can reach the node. The damaged-file message names this as the last resort.
//! - Help if the authority key itself leaks (that needs a release carrying a new
//!   `update-authority.toml`), and a withdrawal published by a stolen authority key stops every
//!   install that sees it: only a record with a higher version lifts it, or a build carrying a
//!   new authority (its pin replaces the kept record, which no longer verifies). Reinstalling
//!   the same build does not lift it, because the state file stays.
//! - Stop a second River from keeping a withdrawal between this one's load of the state and its
//!   swap: that window is milliseconds and the next check sees it.
//!
//! It is independent of freenet.org: whoever controls the update address cannot change or
//! silence it. To publish a rotation or a withdrawal, see `update-authority.toml`. The state
//! file's schema is 2, or 3 once it holds an update-keys record, so that a build from before
//! either record, which would drop it when it rewrote the file, instead treats the file as
//! written by a newer build and leaves it alone. Such an older build can then not update itself
//! either (it cannot note a download): the way on is to install a current build by hand.
//!
//! The private keys never touch the app or this repository. `examples/update_tool.rs`
//! generates them and signs manifests and records; they are Ian's.
//!
//! # Swap and rollback
//!
//! [`Updater::apply`] keeps a copy of the running binary in `<data>/update/previous/`, then renames
//! the new binary over it. The old process keeps running from the old inode. Then
//! [`Updater::launch`] starts the new binary with a handshake file path in its environment and waits
//! for it to appear. The new binary writes it from [`Updater::confirm_started`], once its
//! window's event loop is running. If the new binary exits, or says nothing within
//! [`HANDSHAKE_TIMEOUT`], the old process (still running) restores the previous binary and
//! reports the failure; if it does confirm, the old process exits. The new binary confirms
//! only after its first successful node connection or [`CONFIRM_AFTER`] of running, whichever
//! comes first (see `main.rs`), so a binary that crashes once it is drawing or connecting is
//! not kept. The timeout is long (two minutes) because a slow machine can take a while to open
//! a window, and killing a good binary is worse than waiting.
//!
//! The apply lock is held from the swap until the launch has finished, and the swap refuses to
//! run if the installed file is no longer the one this River started as (another River or a
//! package manager changed it), so a kept "previous" copy is always what it says.
//!
//! The swap is recorded as "probation" in the state file until the new binary confirms. A
//! new binary that is started by hand (no launcher) and fails to confirm
//! [`MAX_UNCONFIRMED_STARTS`] times in a row rolls itself back on its next start; a start is
//! counted only after the command line has been accepted, and a clean exit resets the count, so
//! a good binary that is run with a bad option, or closed at once, is never rolled back. If the
//! rollback itself fails, nothing is started in its place: the failure is printed and left as a
//! notice for the next start, and the probation record is kept. What this
//! cannot rescue: a new binary that cannot even load (a missing library) and is started by hand;
//! the preflight `--version` run before the swap exists to catch that case first, and the kept
//! copy of the old binary is in `previous/` for a manual restore.

#[cfg(windows)]
pub(crate) mod authenticode;
#[cfg(test)]
mod committed_keys;
pub mod host;
pub mod keyrecord;
pub mod keys;
#[cfg(test)]
mod legacy_sig;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
pub mod manifest;
mod net;
mod platform;
mod state;
#[cfg(test)]
// The Windows and macOS end to end tests use a part of it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod testserver;
#[cfg(any(windows, target_os = "macos"))]
mod unpack;
#[cfg(windows)]
mod windows;

use std::ffi::OsString;
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::release::{Version, parse_version};
use freenet_crypto::VerifyingKeySet;
use keys::{KeysRecord, TrustedKeys};
use manifest::{Offer, Refusal, Trust, Verdict};
pub use platform::{Installer, Support};
use state::{Probation, Staged};

use river_app::KeyRecord;

/// Where the manifest lives. Its signature set is at the same address plus `.sigset`, and the
/// update-keys record, when there is one, at the same address plus `.keys`. The freenet/web
/// repository serves `hugo-site/static/river/update/stable/` there through GitHub Pages: HTTPS,
/// no redirect, cached for about ten minutes, and a deploy publishes the manifest and its
/// signature together. Overridden by `RIVER_UPDATE_MANIFEST_URL` in debug and `test-hooks`
/// builds only.
pub const MANIFEST_URL: &str = "https://freenet.org/river/update/stable/manifest.json";
pub const CHANNEL: &str = "stable";

/// The two key sets compiled in, as `build.rs` decoded them from `RIVER_UPDATE_KEYSET_HEX` and
/// `RIVER_UPDATE_RECOVERY_KEYSET_HEX` (it fails the build if either is malformed). Empty when
/// unset: that build trusts nobody and cannot update itself. The release workflow looks for
/// these exact bytes in a binary it cannot run.
static RELEASE_KEYS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/update-keyset.bin"));
static RECOVERY_KEYS: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/update-recovery-keyset.bin"));

/// The key sets a build carries (see [`keys`]).
#[derive(Clone, Debug, Default)]
pub struct CompiledKeys {
    /// `keys_version` in `update-authority.toml`: a record counts only above this.
    pub version: u32,
    pub release: Option<VerifyingKeySet>,
    pub recovery: Option<VerifyingKeySet>,
}

impl CompiledKeys {
    /// The ones in this build. Each is read on its own, so a fault in one leaves the other.
    pub fn shipped() -> CompiledKeys {
        let read = |name: &str, bytes: &[u8]| {
            if bytes.is_empty() {
                return None;
            }
            keys::parse_key_set(bytes)
                .inspect_err(|e| river_app::diag!("River: the {name} update keys: {e}"))
                .ok()
        };
        CompiledKeys {
            version: keys::shipped_keys_version(),
            release: read("release", RELEASE_KEYS),
            recovery: read("recovery", RECOVERY_KEYS),
        }
    }

    /// Neither set: an unconfigured build, which cannot update itself.
    pub fn is_empty(&self) -> bool {
        self.release.is_none() && self.recovery.is_none()
    }
}

const NO_KEYS: &str = "this build of River has no update key, so it cannot update itself";

/// The floors this build starts with: the oldest version and sequence it will accept from a
/// manifest, from `RIVER_UPDATE_MIN_VERSION` and `RIVER_UPDATE_MIN_SEQUENCE` at build time
/// (checked by `build.rs`; both default to nothing).
pub fn build_floor() -> Trust {
    Trust {
        highest_sequence: option_env!("RIVER_UPDATE_MIN_SEQUENCE")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        highest_version: option_env!("RIVER_UPDATE_MIN_VERSION")
            .and_then(|v| parse_version(v).ok()),
    }
}

/// How long the new binary has to confirm it started. Long on purpose: see the module comment.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(120);
/// The new binary confirms after this long running if it has not connected to the node first.
pub const CONFIRM_AFTER: Duration = Duration::from_secs(20);
/// A run at least this long that ends normally is not a failed start.
pub const CLEAN_EXIT_AFTER: Duration = Duration::from_secs(5);
/// A new binary started by hand that did not confirm this many times is rolled back.
pub const MAX_UNCONFIRMED_STARTS: u32 = 2;
/// The environment variable that carries the handshake file path to the new binary.
pub const HANDSHAKE_ENV: &str = "RIVER_UPDATE_HANDSHAKE";
/// How long an apply lock is honoured before it is taken to be left by a crash.
const LOCK_STALE: Duration = Duration::from_secs(10 * 60);
/// Leftovers of an interrupted update older than this are deleted.
const LEFTOVER_AGE: Duration = Duration::from_secs(60 * 60);

pub struct Config {
    pub manifest_url: String,
    pub keys: CompiledKeys,
    pub data_dir: PathBuf,
    pub running: Version,
    pub channel: String,
    /// Allow `http://127.0.0.1` URLs (tests and `test-hooks` builds only).
    pub allow_loopback_http: bool,
    pub clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub handshake_timeout: Duration,
    /// The lowest sequence and version a manifest may carry, before anything is remembered.
    pub floor: Trust,
    /// How long to wait before fetching the manifest again when its signature does not verify
    /// (a CDN can serve a new manifest beside an old signature for a moment).
    pub retry_delay: Duration,
    /// Who signs the pointer record that replaces the Ed25519 key, and where it is; `None`
    /// reads no such record.
    pub key_authority: Option<keyrecord::Authority>,
}

impl Config {
    // Unix seconds for update checks; nothing is signed.
    #[allow(clippy::disallowed_methods)]
    pub fn system_clock() -> Arc<dyn Fn() -> u64 + Send + Sync> {
        Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckResult {
    UpToDate,
    Available(Offer),
}

/// A manifest that verified, kept for the download that follows the check.
struct Checked {
    manifest: Vec<u8>,
    sigset: Vec<u8>,
    sequence: u64,
    offer: Offer,
}

/// A swap that has been made and not yet confirmed. It holds the apply lock until it is
/// dropped, so no second River swaps while this one is launching.
#[derive(Debug)]
pub struct Applied {
    pub version: Version,
    pub install_path: PathBuf,
    /// What to put back if the new version does not start.
    probation: Probation,
    _lock: Lock,
}

pub struct Updater {
    cfg: Config,
    net: net::Net,
    installer: Arc<dyn Installer>,
    checked: Mutex<Option<Checked>>,
    /// The SHA-256 of the installed binary as this River first saw it.
    install_sha: Arc<Mutex<Option<String>>>,
    /// Test hook: runs between the manifest fetch and the state update of a check.
    #[cfg(test)]
    after_fetch: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Runs before a served update-keys record is kept.
    #[cfg(test)]
    before_keep: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

fn remember(slot: &Mutex<Option<String>>, installer: &dyn Installer) {
    let mut sha = slot.lock().unwrap();
    if sha.is_none()
        && let Support::Replaceable { install_path } = installer.support()
        && let Ok(fingerprint) = installer.fingerprint(&install_path)
    {
        *sha = Some(fingerprint);
    }
}

fn io(what: &str, e: std::io::Error) -> String {
    format!("{what}: {e}")
}

impl Updater {
    pub fn new(cfg: Config, installer: Arc<dyn Installer>) -> Updater {
        let net = net::Net::new(cfg.allow_loopback_http);
        Updater {
            cfg,
            net,
            installer,
            checked: Mutex::new(None),
            install_sha: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            after_fetch: Mutex::new(None),
            #[cfg(test)]
            before_keep: Mutex::new(None),
        }
    }

    pub fn running(&self) -> Version {
        self.cfg.running
    }

    pub fn support(&self) -> Support {
        self.installer.support()
    }

    fn dir(&self) -> PathBuf {
        self.cfg.data_dir.join("update")
    }

    fn now(&self) -> u64 {
        (self.cfg.clock)()
    }

    /// The two floors: what this install has accepted, or what the build requires, whichever
    /// is higher.
    fn trust(&self, st: &state::State) -> Trust {
        let seen = Trust {
            highest_sequence: st.highest_sequence,
            highest_version: st
                .highest_version
                .as_deref()
                .and_then(|v| parse_version(v).ok()),
        };
        Trust {
            highest_sequence: seen.highest_sequence.max(self.cfg.floor.highest_sequence),
            highest_version: seen.highest_version.max(self.cfg.floor.highest_version),
        }
    }

    fn platform(&self) -> Result<&'static str, String> {
        self.installer
            .platform_key()
            .ok_or_else(|| "River has no update for this platform".to_string())
    }

    /// Whether this build can verify an update at all.
    pub fn has_keys(&self) -> bool {
        !self.cfg.keys.is_empty()
    }

    /// The key sets manifests are judged by under `st`. Every verification (check, download,
    /// and the second look at apply time) asks here, so a build staged under a key revoked
    /// since is refused. The recovery set is always the compiled-in one; see
    /// [`release_keys`](Self::release_keys) for the other. Errs when this build has neither.
    fn keys(&self, st: &state::State) -> Result<TrustedKeys, String> {
        if !self.has_keys() {
            return Err(NO_KEYS.into());
        }
        Ok(TrustedKeys {
            release: self.release_keys(st),
            recovery: self.cfg.keys.recovery.clone(),
        })
    }

    /// The release key set under `st`, or why none is trusted: the one the update-keys record
    /// names, else the compiled-in one; then the pointer record, if it is at least as new,
    /// replaces the Ed25519 key in it or withdraws it. The pointer record is signed with
    /// Ed25519 alone, so it never supplies a whole set, and cannot undo a withdrawal by the
    /// update-keys record.
    fn release_keys(&self, st: &state::State) -> Result<VerifyingKeySet, String> {
        let (version, set) = match self.kept_keys_record(st) {
            Some(r) => (r.version, r.keys.ok_or(keys::WITHDRAWN)),
            None => (
                self.cfg.keys.version,
                self.cfg.keys.release.clone().ok_or(NO_KEYS),
            ),
        };
        let authority = self.cfg.key_authority.as_ref();
        let kept = st.key_record.as_deref();
        match keyrecord::effective(authority, kept) {
            keyrecord::Effective::Damaged => return Err(keyrecord::DAMAGED.into()),
            _ if keyrecord::version(authority, kept).is_none_or(|v| v < version) => {}
            keyrecord::Effective::Compiled => {}
            keyrecord::Effective::Withdrawn => return Err(keys::WITHDRAWN.into()),
            keyrecord::Effective::Key(key) => return keys::with_ed25519(&set?, &key),
        }
        Ok(set?)
    }

    /// The update-keys record in force: the kept one, judged again, if it is newer than the
    /// keys compiled into this build. One that no longer verifies counts as none, as deleting
    /// the file would: each check reads the published record again.
    fn kept_keys_record(&self, st: &state::State) -> Option<KeysRecord> {
        let bytes = hex::decode(st.keys_record.as_deref()?).ok()?;
        self.open_keys_record(&bytes)
    }

    /// The update-keys record in `bytes`, if the recovery keys signed it and it is newer than
    /// this build.
    fn open_keys_record(&self, bytes: &[u8]) -> Option<KeysRecord> {
        KeysRecord::open(bytes, self.cfg.keys.recovery.as_ref()?)
            .ok()
            .filter(|r| r.version > self.cfg.keys.version)
    }

    /// Read the update-keys record published beside the manifest and keep it if it is newer
    /// than the one kept. There is normally none, and no failure to read it stops a check.
    fn take_keys_record(&self) -> Result<(), String> {
        let url = format!("{}.keys", self.cfg.manifest_url);
        let Ok(bytes) = self.net.get_small(&url, keys::MAX_RECORD_BYTES) else {
            return Ok(());
        };
        let Some(served) = self.open_keys_record(&bytes) else {
            return Ok(());
        };
        let newer = |st: &state::State| {
            self.kept_keys_record(st)
                .is_none_or(|kept| served.version > kept.version)
        };
        if !newer(&state::try_load(&self.cfg.data_dir)?) {
            return Ok(());
        }
        #[cfg(test)]
        if let Some(hook) = self.before_keep.lock().unwrap().as_ref() {
            hook();
        }
        // Judged again under the state lock, as in `take_key_record`.
        state::modify(&self.cfg.data_dir, |st| {
            if newer(st) {
                st.keys_record = Some(hex::encode(&bytes));
            }
        })
    }

    /// Where the update-key record is, for the node fetch that comes before each check.
    pub fn key_record_id(&self) -> Option<[u8; 32]> {
        self.cfg.key_authority.as_ref().map(|a| a.pointer_id())
    }

    /// Keep `record` if it is a verified record above the one kept.
    fn take_key_record(&self, record: &KeyRecord) -> Result<(), String> {
        let Some(authority) = &self.cfg.key_authority else {
            return Ok(());
        };
        let st = state::try_load(&self.cfg.data_dir)?;
        if keyrecord::judge(authority, st.key_record.as_deref(), record).is_none() {
            return Ok(());
        }
        // Judged again under the state lock: another River may have kept a newer one meanwhile.
        state::modify(&self.cfg.data_dir, |st| {
            if let Some(new) = keyrecord::judge(authority, st.key_record.as_deref(), record) {
                st.key_record = Some(new);
            }
        })
    }

    /// Remember what the installed binary is, the first time. It is compared at swap time, and
    /// a swap is refused while it is unknown.
    pub fn remember_install(&self) {
        remember(&self.install_sha, self.installer.as_ref());
    }

    /// Record the installed binary's hash on a thread, at start-up, so the swap guard has
    /// something to compare with however early an update is applied.
    pub fn remember_install_in_background(&self) {
        let (sha, installer) = (self.install_sha.clone(), self.installer.clone());
        std::thread::spawn(move || remember(&sha, installer.as_ref()));
    }

    /// Delete what an interrupted update left behind, once it is old enough to be nobody's.
    pub fn sweep(&self) {
        let old = |p: &Path| {
            fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > LEFTOVER_AGE)
        };
        let clean = |dir: &Path, prefixes: &[&str]| {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if prefixes.iter().any(|p| name.starts_with(p)) && old(&entry.path()) {
                    // A staged macOS bundle is a directory; never follows a link.
                    platform::remove_any(&entry.path());
                }
            }
        };
        clean(&self.dir(), &["handshake-"]);
        // Only the temporary files a save leaves (`update-state.json.<pid>.<n>.tmp`), never the
        // `.bak` kept for a damaged file or a live lock.
        if let Ok(entries) = fs::read_dir(&self.cfg.data_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("update-state.json.")
                    && name.ends_with(".tmp")
                    && old(&entry.path())
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        if let Support::Replaceable { install_path } = self.installer.support()
            && let Some(dir) = install_path.parent()
        {
            clean(
                dir,
                &[
                    ".river-update-",
                    ".river-restore-",
                    ".river-copy-",
                    ".river-write-test-",
                    // Windows: the exe a swap renamed aside, which could not be deleted while
                    // it was running.
                    ".river-old-",
                ],
            );
        }
    }

    fn fetch_verified(
        &self,
        keys: &TrustedKeys,
    ) -> Result<(Vec<u8>, Vec<u8>, manifest::Manifest), String> {
        let url = &self.cfg.manifest_url;
        let fetch = || -> Result<(Vec<u8>, Vec<u8>), String> {
            let manifest = self.net.get_small(url, manifest::MAX_MANIFEST_BYTES)?;
            let sigset = self
                .net
                .get_small(&format!("{url}.sigset"), keys::MAX_SIGSET_BYTES)
                .map_err(|e| format!("couldn't read the update manifest's signatures: {e}"))?;
            Ok((manifest, sigset))
        };
        let (mut manifest, mut sigset) = fetch()?;
        let mut verified = manifest::verify_and_parse(&manifest, &sigset, keys);
        if matches!(
            verified,
            Err(Refusal::BadSignature | Refusal::NoReleaseKeys(_))
        ) {
            // A CDN can serve the new manifest next to the old signatures for a short while:
            // fetch both once more before calling them bad.
            std::thread::sleep(self.cfg.retry_delay);
            (manifest, sigset) = fetch()?;
            verified = manifest::verify_and_parse(&manifest, &sigset, keys);
        }
        let parsed = verified.map_err(|r| r.to_string())?;
        Ok((manifest, sigset, parsed))
    }

    /// Fetch and verify the manifest and say whether it offers something newer. `record` is
    /// what the node said about the update-key record just now.
    pub fn check(&self, record: &KeyRecord) -> Result<CheckResult, String> {
        state::try_load(&self.cfg.data_dir)?;
        if !self.has_keys() {
            return Err(NO_KEYS.into());
        }
        self.take_key_record(record)?;
        self.take_keys_record()?;
        let keys = self.keys(&state::try_load(&self.cfg.data_dir)?)?;
        if keys.release.is_err() {
            // An offer the release keys signed earlier no longer stands.
            *self.checked.lock().unwrap() = None;
        }
        self.sweep();
        self.remember_install();
        let (manifest, sigset, parsed) = self.fetch_verified(&keys)?;
        let platform = self.platform()?;
        let now = self.now();
        #[cfg(test)]
        if let Some(hook) = self.after_fetch.lock().unwrap().as_ref() {
            hook();
        }
        let verdict = state::modify(&self.cfg.data_dir, |st| {
            // Under the state lock the key in force may no longer be the one the manifest was
            // fetched under (another River kept a rotation or a withdrawal during a slow
            // fetch): verify it again before any floor moves.
            manifest::verify_and_parse(&manifest, &sigset, &self.keys(st)?).map_err(|r| {
                format!("{r}; River's update key may have changed during the check, so try again")
            })?;
            let trust = self.trust(st);
            let verdict = manifest::evaluate(
                &parsed,
                self.cfg.running,
                &self.cfg.channel,
                platform,
                now,
                trust,
            )
            .map_err(|r| r.to_string())?;
            // Only a manifest that passed everything moves the floor.
            let trust = trust.accepting(&parsed);
            st.highest_sequence = trust.highest_sequence;
            st.highest_version = trust.highest_version.map(|v| v.to_string());
            st.last_checked = Some(now);
            Ok::<_, String>(verdict)
        })??;
        match verdict {
            Verdict::UpToDate => {
                *self.checked.lock().unwrap() = None;
                Ok(CheckResult::UpToDate)
            }
            Verdict::Available(offer) => {
                *self.checked.lock().unwrap() = Some(Checked {
                    manifest,
                    sigset,
                    sequence: parsed.sequence,
                    offer: offer.clone(),
                });
                Ok(CheckResult::Available(offer))
            }
        }
    }

    fn require_replaceable(&self) -> Result<PathBuf, String> {
        match self.installer.support() {
            Support::Replaceable { install_path } => Ok(install_path),
            Support::External(why) | Support::Unsupported(why) => Err(why),
        }
    }

    /// Delete the staged update and forget it.
    fn discard_staged(&self) {
        let _ = fs::remove_dir_all(self.dir().join("staged"));
        let _ = state::modify(&self.cfg.data_dir, |st| st.staged = None);
    }

    /// Whether the staged update's verified manifest is still the one on offer: the same
    /// sequence and artifact hash, and it would still pass every rule today. Otherwise it is
    /// stale (re-signed, expired, superseded) and must not be reused.
    fn staged_is_current(&self, st: &state::State, offer: &Offer, sequence: u64) -> bool {
        let Some(staged) = &st.staged else {
            return false;
        };
        let (Ok(manifest), Ok(sigset)) = (fs::read(&staged.manifest), fs::read(&staged.signature))
        else {
            return false;
        };
        let Ok(keys) = self.keys(st) else {
            return false;
        };
        let Ok(parsed) = manifest::verify_and_parse(&manifest, &sigset, &keys) else {
            return false;
        };
        let Ok(platform) = self.platform() else {
            return false;
        };
        parsed.sequence == sequence
            && staged.artifact.exists()
            && matches!(
                manifest::evaluate(&parsed, self.cfg.running, &self.cfg.channel, platform, self.now(), self.trust(st)),
                Ok(Verdict::Available(o)) if o.artifact.sha256 == offer.artifact.sha256 && o.version == offer.version
            )
    }

    /// The version already downloaded and verified by an earlier run, if it is still usable.
    pub fn staged_version(&self) -> Option<Version> {
        let st = state::load(&self.cfg.data_dir);
        let staged = st.staged.as_ref()?;
        let v = parse_version(&staged.version).ok()?;
        let parsed = {
            let manifest = fs::read(&staged.manifest).ok()?;
            let sigset = fs::read(&staged.signature).ok()?;
            manifest::verify_and_parse(&manifest, &sigset, &self.keys(&st).ok()?).ok()?
        };
        let verdict = manifest::evaluate(
            &parsed,
            self.cfg.running,
            &self.cfg.channel,
            self.platform().ok()?,
            self.now(),
            self.trust(&st),
        );
        (staged.artifact.exists()
            && v > self.cfg.running
            && matches!(verdict, Ok(Verdict::Available(_))))
        .then_some(v)
    }

    /// Download the artifact the last [`check`](Updater::check) offered. On success it is on
    /// disk, its size and SHA-256 matching the signed manifest.
    pub fn download(&self, progress: &mut dyn FnMut(u64, u64)) -> Result<Version, String> {
        self.require_replaceable()?;
        // Not while another River is applying what is staged: discarding it would pull the
        // files out from under that swap.
        let _lock = Lock::take(&self.dir().join("apply.lock"))?;
        let st = state::try_load(&self.cfg.data_dir)?;
        let keys = self.keys(&st)?;
        self.sweep();
        let (offer, manifest_bytes, sigset, sequence) = {
            let mut checked = self.checked.lock().unwrap();
            let c = checked.as_ref().ok_or("check for updates first")?;
            // The offer was verified by a check that may have run under another key: judge it
            // under the key trusted now, so one checked before a rotation stages nothing.
            if let Err(refusal) = manifest::verify_and_parse(&c.manifest, &c.sigset, &keys) {
                *checked = None;
                return Err(refusal.to_string());
            }
            (
                c.offer.clone(),
                c.manifest.clone(),
                c.sigset.clone(),
                c.sequence,
            )
        };
        if self.staged_is_current(&st, &offer, sequence) {
            return Ok(offer.version);
        }
        let dir = self.dir();
        let staged_dir = dir.join("staged");
        // Only ever one staged update; a stale one is replaced.
        self.discard_staged();
        fs::create_dir_all(&staged_dir).map_err(|e| io("couldn't create the update folder", e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        let artifact_path = staged_dir.join(format!("river-{}.artifact", offer.version));
        let part = staged_dir.join("download.part");
        let result = (|| -> Result<(), String> {
            let mut file =
                fs::File::create(&part).map_err(|e| io("couldn't save the update", e))?;
            let sum = self.net.download(
                &offer.artifact.url,
                offer.artifact.size,
                net::ARTIFACT_DEADLINE,
                &mut file,
                &mut |got, total| progress(got, total.unwrap_or(offer.artifact.size)),
            )?;
            file.sync_all()
                .map_err(|e| io("couldn't save the update", e))?;
            if hex::encode(sum) != offer.artifact.sha256 {
                return Err(
                    "the download does not match its signed checksum, so it was discarded".into(),
                );
            }
            // Close it before renaming: a file with an open handle cannot be renamed on Windows.
            drop(file);
            state::retry_denied(|| fs::rename(&part, &artifact_path))
                .map_err(|e| io("couldn't save the update", e))
        })();
        if let Err(e) = result {
            let _ = fs::remove_dir_all(&staged_dir);
            return Err(e);
        }
        let manifest_path = staged_dir.join("manifest.json");
        let signature_path = staged_dir.join("manifest.json.sigset");
        fs::write(&manifest_path, &manifest_bytes)
            .map_err(|e| io("couldn't save the update", e))?;
        fs::write(&signature_path, &sigset).map_err(|e| io("couldn't save the update", e))?;
        state::modify(&self.cfg.data_dir, |st| {
            st.staged = Some(Staged {
                version: offer.version.to_string(),
                artifact: artifact_path,
                manifest: manifest_path,
                signature: signature_path,
            })
        })?;
        Ok(offer.version)
    }

    /// Re-verify the staged update from disk, unpack it, and swap it in. After this the new
    /// binary is installed and the old one keeps running until [`launch`](Updater::launch).
    /// A staged update that fails any check is discarded, so the next check starts clean.
    pub fn apply(&self) -> Result<Applied, String> {
        let install_path = self.require_replaceable()?;
        let lock = Lock::take(&self.dir().join("apply.lock"))?;
        let mut st = state::try_load(&self.cfg.data_dir)?;
        if let Some(p) = st.probation.clone() {
            // A swap that was never confirmed. If this River is the one that was replaced (the
            // launch failed and so did the rollback), try the rollback again now; otherwise
            // the swapped-in binary is still on probation and nothing more is applied.
            // A record written just before a swap that never happened (River was killed in
            // between, or the record could not be cleared afterwards): the install is still
            // what this River started as and there is no copy. Nothing to roll back.
            let never_swapped = p.from == self.cfg.running.to_string()
                && fs::symlink_metadata(&p.previous).is_err()
                && p.install_path == install_path
                && self.installer.fingerprint(&install_path).ok().as_deref()
                    == Some(p.previous_sha256.as_str());
            if never_swapped {
                state::modify(&self.cfg.data_dir, |s| {
                    if s.probation.as_ref() == Some(&p) {
                        s.probation = None;
                    }
                })?;
                st = state::try_load(&self.cfg.data_dir)?;
            } else if p.from == self.cfg.running.to_string() {
                let (message, restored) =
                    self.restore_probation(&p, "the earlier restore did not finish");
                if !restored {
                    return Err(message);
                }
                st = state::try_load(&self.cfg.data_dir)?;
            } else {
                return Err("the last update has not been confirmed yet".into());
            }
        }
        match self.apply_locked(&st, &install_path) {
            Ok((version, probation)) => Ok(Applied {
                version,
                install_path,
                probation,
                _lock: lock,
            }),
            Err(e) => {
                self.discard_staged();
                Err(e)
            }
        }
    }

    fn apply_locked(
        &self,
        st: &state::State,
        install_path: &Path,
    ) -> Result<(Version, Probation), String> {
        let staged = st.staged.clone().ok_or("there is no downloaded update")?;
        let read = |p: &Path| fs::read(p).map_err(|e| io("couldn't read the downloaded update", e));
        let manifest_bytes = read(&staged.manifest)?;
        let sigset = read(&staged.signature)?;
        // Judged under the key trusted NOW, not the one that signed it when it was downloaded.
        let parsed = manifest::verify_and_parse(&manifest_bytes, &sigset, &self.keys(st)?)
            .map_err(|r| r.to_string())?;
        let verdict = manifest::evaluate(
            &parsed,
            self.cfg.running,
            &self.cfg.channel,
            self.platform()?,
            self.now(),
            self.trust(st),
        )
        .map_err(|r| r.to_string())?;
        let Verdict::Available(offer) = verdict else {
            return Err("the downloaded update is no longer newer than this River".into());
        };
        if offer.version.to_string() != staged.version {
            return Err("the downloaded update is not the one its manifest names".into());
        }
        // Hash and unpack from the one open file, so nothing can swap it between the two.
        let mut file = fs::File::open(&staged.artifact)
            .map_err(|e| io("couldn't read the downloaded update", e))?;
        let (sum, len) = hash_file(
            file.try_clone()
                .map_err(|e| io("couldn't read the downloaded update", e))?,
        )
        .map_err(|e| io("couldn't read the downloaded update", e))?;
        if len != offer.artifact.size || hex::encode(sum) != offer.artifact.sha256 {
            return Err("the downloaded update does not match its signed checksum".into());
        }
        file.seek(SeekFrom::Start(0))
            .map_err(|e| io("couldn't read the downloaded update", e))?;
        let prepared = self.installer.prepare(file, offer.version, install_path)?;
        let previous_dir = self.dir().join("previous");
        // `.exe` on Windows and `.app` on macOS, so the copy a failed rollback points the user
        // at can be opened.
        let previous = previous_dir.join(format!(
            "river-{}{}",
            self.cfg.running,
            if cfg!(windows) {
                ".exe"
            } else if cfg!(target_os = "macos") {
                ".app"
            } else {
                ""
            }
        ));
        let _ = fs::remove_dir_all(&previous_dir);
        let Some(expected) = self.install_sha.lock().unwrap().clone() else {
            platform::remove_any(&prepared);
            return Err(
                "River has not finished noting what is installed; try again in a moment".into(),
            );
        };
        // Recorded before the swap, so a River killed between the swap and the record cannot
        // leave the new build with no rollback. The swap refuses unless the install hashes to
        // `expected`, which is therefore what the kept copy hashes to.
        let probation = Probation {
            from: self.cfg.running.to_string(),
            to: offer.version.to_string(),
            install_path: install_path.to_path_buf(),
            previous: previous.clone(),
            previous_sha256: expected.clone(),
            starts: 0,
        };
        if let Err(e) = state::modify(&self.cfg.data_dir, |s| {
            s.probation = Some(probation.clone());
        }) {
            platform::remove_any(&prepared);
            return Err(e);
        }
        if let Err(e) = self
            .installer
            .swap(&prepared, install_path, &previous, Some(&expected))
        {
            platform::remove_any(&prepared);
            // Normally the install is as it was, and the copy and the record go. If the swap
            // left nothing at the install path (Windows: the new exe would not go in and the
            // old one would not go back), the kept copy is what can bring River back, so the
            // copy and the record stay and the message says where it is.
            if fs::symlink_metadata(install_path).is_ok() {
                let _ = fs::remove_dir_all(&previous_dir);
                report_unrecorded(
                    "the refused swap",
                    state::modify(&self.cfg.data_dir, |s| {
                        if s.probation.as_ref() == Some(&probation) {
                            s.probation = None;
                        }
                    }),
                );
                return Err(e);
            }
            return Err(format!(
                "{e}. River is no longer at {}; a copy of it is at {}",
                install_path.display(),
                previous.display()
            ));
        }
        report_unrecorded(
            "the finished download",
            state::modify(&self.cfg.data_dir, |s| s.staged = None),
        );
        let _ = fs::remove_dir_all(self.dir().join("staged"));
        Ok((offer.version, probation))
    }

    /// Start the swapped-in binary and wait for it to confirm. If it does not, restore the
    /// previous binary and say so. On `Ok` the caller should exit: the new binary is running.
    pub fn launch(&self, applied: &Applied, args: &[OsString]) -> Result<(), String> {
        // A unique handshake file name; nothing is signed.
        #[allow(clippy::disallowed_methods)]
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let marker = self
            .dir()
            .join(format!("handshake-{}-{}", std::process::id(), unique));
        let _ = fs::remove_file(&marker);
        let mut child = match self.installer.spawn(
            &applied.install_path,
            args,
            &[
                (HANDSHAKE_ENV, marker.to_string_lossy().into_owned()),
                (crate::winstall::NO_OFFER_ENV, "1".to_owned()),
            ],
        ) {
            Ok(c) => c,
            Err(e) => {
                return Err(self
                    .restore_probation(
                        &applied.probation,
                        &format!("the new River would not start: {e}"),
                    )
                    .0);
            }
        };
        let deadline = std::time::Instant::now() + self.cfg.handshake_timeout;
        let failure = loop {
            if fs::read_to_string(&marker).is_ok_and(|s| s.trim() == applied.version.to_string()) {
                let _ = fs::remove_file(&marker);
                return Ok(());
            }
            match child.try_wait() {
                Ok(Some(status)) => break format!("the new River exited at once ({status})"),
                Ok(None) => {}
                Err(e) => break format!("couldn't watch the new River: {e}"),
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break "the new River did not start in time".to_string();
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let _ = fs::remove_file(&marker);
        Err(self.restore_probation(&applied.probation, &failure).0)
    }

    /// Put the previous binary back, described by `p`. Returns what to tell the user and
    /// whether it worked. The restore is done first and outside the state lock, so a damaged
    /// state file or a lock left by a crashed River cannot stop it; the record is updated
    /// afterwards. When the restore failed the probation record stays, so it is not forgotten.
    fn restore_probation(&self, p: &Probation, why: &str) -> (String, bool) {
        let outcome = self
            .installer
            .restore(&p.previous, &p.previous_sha256, &p.install_path);
        let (message, restored) = match &outcome {
            Ok(()) => (
                format!(
                    "River {} did not start ({why}), so River went back to {}.",
                    p.to, p.from
                ),
                true,
            ),
            Err(e) => (
                format!(
                    "River {} did not start ({why}), and the previous version could not be \
                     restored: {e}. A copy is at {}.",
                    p.to,
                    p.previous.display()
                ),
                false,
            ),
        };
        // Best effort: the binary is already back (or not), whatever the notes say.
        report_unrecorded(
            "the rollback",
            state::modify(&self.cfg.data_dir, |st| {
                if restored && st.probation.as_ref().is_some_and(|q| q.to == p.to) {
                    st.probation = None;
                }
                st.notice = Some(message.clone());
            }),
        );
        (message, restored)
    }

    /// Call as early as possible once the command line has been accepted, with whether a
    /// launcher is waiting for this process (the handshake variable is set). A binary that was
    /// swapped in and has not yet confirmed counts the start, and after
    /// [`MAX_UNCONFIRMED_STARTS`] it rolls itself back (returns the previous binary's path for
    /// the caller to start in its place). If the rollback fails it starts nothing else: the
    /// failure is printed and kept as a notice.
    pub fn on_start(&self, supervised: bool) -> Option<PathBuf> {
        let st = state::load(&self.cfg.data_dir);
        let p = st.probation.clone()?;
        if p.to != self.cfg.running.to_string() {
            // Not the swapped-in version. Drop the record only if this IS the installed
            // binary (the install was changed since: a manual restore, a later version). A
            // different copy started by hand, from `previous/` say, says nothing about the
            // swap that is on probation.
            if matches!(
                self.installer.support(),
                Support::Replaceable { install_path } if install_path == p.install_path
            ) {
                let _ = state::modify(&self.cfg.data_dir, |s| s.probation = None);
            }
            return None;
        }
        if supervised {
            return None;
        }
        let starts = p.starts + 1;
        if starts > MAX_UNCONFIRMED_STARTS {
            let (message, restored) = self.restore_probation(&p, "it kept failing to start");
            if restored {
                return Some(self.installer.executable(&p.install_path));
            }
            river_app::diag!("River: {message}");
            return None;
        }
        report_unrecorded(
            "this start",
            state::modify(&self.cfg.data_dir, |s| {
                if let Some(p) = s.probation.as_mut() {
                    p.starts = starts;
                }
            }),
        );
        None
    }

    /// The window closed normally after `ran`. A start that lasted at least
    /// [`CLEAN_EXIT_AFTER`] was not a failure, so the count is reset; a run that ends sooner
    /// (a binary whose window opens and returns at once) stays counted.
    pub fn clean_exit(&self, ran: Duration) {
        if ran < CLEAN_EXIT_AFTER {
            return;
        }
        let _ = state::modify(&self.cfg.data_dir, |s| {
            if let Some(p) = s.probation.as_mut()
                && p.to == self.cfg.running.to_string()
            {
                p.starts = 0;
            }
        });
    }

    /// Write the marker a waiting launcher looks for, and nothing else: probation is left to a
    /// start that really ran (see [`confirm_started`](Self::confirm_started)).
    pub fn signal_started(&self, handshake: Option<&Path>) {
        if let Some(path) = handshake
            && path.parent() == Some(self.dir().as_path())
        {
            let _ = fs::File::create(path)
                .and_then(|mut f| f.write_all(self.cfg.running.to_string().as_bytes()));
        }
    }

    /// The new binary is up: tell the launcher, and end probation.
    pub fn confirm_started(&self, handshake: Option<&Path>) {
        self.signal_started(handshake);
        report_unrecorded(
            "the confirmed start",
            state::modify(&self.cfg.data_dir, |st| {
                if st
                    .probation
                    .as_ref()
                    .is_some_and(|p| p.to == self.cfg.running.to_string())
                {
                    st.probation = None;
                }
            }),
        );
    }

    /// A message left by an automatic rollback, once.
    pub fn take_notice(&self) -> Option<String> {
        state::modify(&self.cfg.data_dir, |st| st.notice.take())
            .ok()
            .flatten()
    }
}

/// Say, without any of the notes' content, that a change to the update notes was not saved
/// (they were busy or unreadable). The caller carries on, as before; this only makes a start
/// that was not counted, or a swap that was not confirmed, visible.
fn report_unrecorded<T>(what: &str, result: Result<T, String>) {
    if let Err(e) = result {
        river_app::diag!("River: the update notes did not record {what}: {e}");
    }
}

fn hash_file(mut file: fs::File) -> std::io::Result<([u8; 32], u64)> {
    use std::io::Read;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut len = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok((hasher.finalize().into(), len));
        }
        len += n as u64;
        hasher.update(&buf[..n]);
    }
}

/// A lock file that excludes a second River doing the same swap.
#[derive(Debug)]
struct Lock(PathBuf);

impl Lock {
    fn take(path: &Path) -> Result<Lock, String> {
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        for _ in 0..2 {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
            {
                Ok(_) => return Ok(Lock(path.to_path_buf())),
                // "Permission denied" is what Windows says for a lock file that was deleted a
                // moment ago and has not gone yet: the same as being held.
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
                    ) =>
                {
                    let stale = fs::metadata(path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age > LOCK_STALE);
                    if !stale {
                        return Err("another River is updating right now".into());
                    }
                    let _ = fs::remove_file(path);
                }
                Err(e) => return Err(io("couldn't lock the update", e)),
            }
        }
        Err("another River is updating right now".into())
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

// The end-to-end tests run real shell scripts through the Linux installer.
#[cfg(all(test, target_os = "linux"))]
mod tests;

// The same end to end on Windows and macOS, through their real installers and a real program.
#[cfg(all(test, any(windows, target_os = "macos")))]
mod tests_native;

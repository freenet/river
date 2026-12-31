// Test code stamps arbitrary times; the rule is for what production signs (freenet/river#971).
#![allow(clippy::disallowed_methods)]
//! The release-signing tool for River's self-update. Not shipped in the app.
//!
//! ```text
//! update_tool keygen <private-key-file>
//!     Make a new Ed25519 signing key. Writes the private key (hex, mode 0600) to the file and
//!     prints the public key. Refuses to overwrite a file.
//!
//! update_tool new-seed <file>
//!     Write a new random seed (hex, mode 0600), from which the ML-DSA release key or the whole
//!     recovery key set is derived. Prints nothing. Refuses to overwrite a file.
//!
//! update_tool keyset --pubkey <hex> --pq-seed <file>
//! update_tool keyset --recovery-seed <file>
//!     Print a PUBLIC key set as one line of hex: the release set (that Ed25519 key and the
//!     seed's ML-DSA key), or the recovery set (both from the seed).
//!
//! update_tool sign --key <private-key-file> --pq-seed <file> --keyset <file> \
//!       --version 0.2.0 --out <dir> \
//!       --artifact linux-x86_64=https://host/River-0.2.0-linux-x86_64.tar.gz=./River-0.2.0-linux-x86_64.tar.gz \
//!       --artifact windows-x86_64=https://host/River-0.2.0-windows-x86_64.zip=./River-0.2.0-windows-x86_64.zip \
//!       --artifact macos-universal=https://host/River-0.2.0-macos-universal.zip=./River-0.2.0-macos-universal.zip \
//!       [--artifact ...] [--sequence N] [--released-at UNIX] [--expires-in-days 30] \
//!       [--min-supported 0.0.0] [--channel stable] [--notes TEXT]
//!     Hash each artifact, write <dir>/manifest.json, <dir>/manifest.json.sigset (both
//!     signatures) and <dir>/manifest.json.sig (for installs from before both were required).
//!     --keyset is the committed set the result must verify under (update-keyset.hex), so a
//!     wrong key or seed writes nothing.
//!     --sequence defaults to the current unix time, which rises with every signing.
//!     With --recovery-seed <file> in place of --pq-seed, the recovery keys make the signature
//!     set (--keyset is then update-recovery-keyset.hex), and --key is optional: without it no
//!     .sig is written and older installs see no update.
//!
//! update_tool resign --key <private-key-file> --pq-seed <file> --keyset <file> \
//!       --manifest <file> --sigset <file> --sig <file> --out <dir> \
//!       [--expires-in-days 30] [--allow-expired] [--first-sigset]
//!     Sign the same manifest again with a later expiry (now plus the days); everything else,
//!     `sequence` included, is kept. The manifest must verify under these keys, both ways, and
//!     must not have expired (`--allow-expired`, by hand only, re-signs one that has: check
//!     first that it is the release that should be live). `--first-sigset`, by hand and once,
//!     takes a manifest published before there were signature sets: only its .sig is checked, so
//!     compare it with the release first. Keeping the sequence means installs take the re-signed
//!     copy (they refuse only a LOWER sequence), a download already staged under it stays
//!     current, and a re-signed older release can never outrank a newer one published since.
//!     What the daily re-sign uses (`apps/scripts/resign-update-manifest.sh`).
//!
//! update_tool verify --keyset <file> [--recovery-keyset <file>] --manifest <file> \
//!       --sigset <file> [--pubkey <hex> --sig <file>]
//!     Check a manifest the way the app does, and with --pubkey also the way older installs do.
//!
//! update_tool times (the options of verify)
//!     Verify like `verify`, then print `<expires_at> <sequence>` (two integers), for scripts.
//!
//! update_tool check-key <hex>
//!     Exit 0 if the 64 hex digits are an update-signing public key the app would accept in an
//!     update-key (pointer) record (a canonical point, not weak, not all zero), else 1.
//!
//! update_tool check-keyset <file>
//!     Exit 0 if the file holds a key set the app would accept, else 1.
//!
//! update_tool sign-record --recovery-seed <file> --recovery-keyset <file> --version <N> \
//!       (--keyset <file> | --withdraw) --out <file>
//!     Write the update-keys record that makes every install trust the key set in --keyset from
//!     now on, or no release keys at all. Refuses a version that installs would ignore, not
//!     above `keys_version`. See `apps/desktop/update-authority.toml`.
//!
//! update_tool verify-record --recovery-keyset <file> --record <file>
//!     Check a record the way the app does and print what it says.
//! ```
//!
//! # Where the keys live, and replacing them
//!
//! The public halves are committed in `apps/desktop/`: `update-keyset.hex` (the release set),
//! `update-recovery-keyset.hex`, and `update-pubkey.hex` (the release set's Ed25519 key alone,
//! for checking `.sig`). The release workflow reads both sets into `RIVER_UPDATE_KEYSET_HEX` and
//! `RIVER_UPDATE_RECOVERY_KEYSET_HEX` for the build and compares the built binary with them. The
//! private halves of the release set stay in `~/.freenet-signing/` and 1Password, the recovery
//! seed in 1Password only; none is ever in the repository.
//!
//! New release keys are a new release, because the sets are compiled into each build. How
//! installed versions are told is in `apps/desktop/update-authority.toml`.
//!
//! # Publishing a release
//!
//! 1. Sign: `update_tool sign ... --out <dir>` (with `--expires-in-days 30`, the default).
//! 2. Copy `manifest.json`, `manifest.json.sigset` and `manifest.json.sig` into
//!    `hugo-site/static/river/update/stable/` of the freenet/web repository and merge it.
//!    freenet.org is GitHub Pages: a deploy publishes the files together, and caches serve the old
//!    ones for up to about ten minutes.
//! 3. Sign again before `expires_at`, even with no new release, or clients stop seeing updates
//!    ("the update manifest has expired"). `apps/scripts/resign-update-manifest.sh`, run daily
//!    on nova, does this with `resign` when fewer than ten days are left, and emails when it
//!    cannot.
//!
//! Keep the private keys off any machine that builds untrusted code, and out of CI logs.

#![allow(dead_code)]

#[path = "../src/update/keys.rs"]
mod keys;
#[path = "../src/update/legacy_sig.rs"]
mod legacy_sig;
#[path = "../src/update/manifest.rs"]
mod manifest;
#[path = "../src/release.rs"]
mod release;

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::process::exit;
use std::time::{SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signer, SigningKey};
use freenet_crypto::{
    AlgId, Signature, SignatureSet, SigningKeySet, VerifyingKey, VerifyingKeySet, signed_message,
};
use sha2::{Digest, Sha256};

use keys::{
    KeysRecord, MANIFEST_DOMAIN, RECORD_DOMAIN, REQUIRED, TrustedKeys, parse_key_set,
    usable_ed25519,
};
use legacy_sig::{signed_bytes, verify_and_parse_legacy};
use manifest::{Artifact, FORMAT, MAX_FUTURE_SKEW_SECS, Manifest, verify_and_parse};

fn die(msg: &str) -> ! {
    eprintln!("update_tool: {msg}");
    exit(1);
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("keygen") => {
            let seed = write_seed(&file_arg(args.next(), "keygen"));
            let key = SigningKey::from_bytes(&seed);
            println!("{}", hex::encode(key.verifying_key().to_bytes()));
        }
        Some("new-seed") => {
            write_seed(&file_arg(args.next(), "new-seed"));
        }
        Some("keyset") => keyset(args.collect()),
        Some("sign") => sign(args.collect()),
        Some("resign") => resign(args.collect()),
        Some("times") => times(args.collect()),
        Some("verify") => verify(args.collect()),
        Some("check-key") => check_key(args.collect()),
        Some("check-keyset") => {
            read_key_set(&file_arg(args.next(), "check-keyset"));
        }
        Some("sign-record") => sign_record(args.collect()),
        Some("verify-record") => verify_record(args.collect()),
        _ => die(
            "usage: update_tool keygen|new-seed|keyset|sign|resign|times|verify|check-key|\
             check-keyset|sign-record|verify-record (see the top of examples/update_tool.rs)",
        ),
    }
}

fn file_arg(arg: Option<String>, command: &str) -> String {
    arg.unwrap_or_else(|| die(&format!("{command} needs a file name")))
}

fn read_file(path: &str) -> Vec<u8> {
    fs::read(path).unwrap_or_else(|e| die(&format!("couldn't read {path}: {e}")))
}

/// A new random seed, written to a new file only this user can read.
fn write_seed(path: &str) -> [u8; 32] {
    let mut seed = [0u8; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut seed))
        .unwrap_or_else(|e| die(&format!("no randomness: {e}")));
    let mut file = fs::OpenOptions::new();
    file.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        file.mode(0o600);
    }
    use std::io::Write;
    file.open(path)
        .and_then(|mut f| writeln!(f, "{}", hex::encode(seed)))
        .unwrap_or_else(|e| die(&format!("couldn't write {path}: {e}")));
    seed
}

fn load_seed(path: &str) -> [u8; 32] {
    let text =
        fs::read_to_string(path).unwrap_or_else(|e| die(&format!("couldn't read {path}: {e}")));
    hex::decode(text.trim())
        .ok()
        .and_then(|b| b.try_into().ok())
        .unwrap_or_else(|| die(&format!("{path} does not hold 64 hex digits")))
}

/// The key set in a file of hex, if the app would accept it.
fn read_key_set(path: &str) -> VerifyingKeySet {
    let text = String::from_utf8(read_file(path)).unwrap_or_default();
    hex::decode(text.trim())
        .map_err(|e| e.to_string())
        .and_then(|b| parse_key_set(&b))
        .unwrap_or_else(|e| die(&format!("{path}: {e}")))
}

fn derive(seed: &[u8; 32], algs: &[AlgId]) -> SigningKeySet {
    SigningKeySet::from_seed(seed, algs).unwrap_or_else(|e| die(&format!("{e:?}")))
}

fn keyset(args: Vec<String>) {
    let (o, _) = options(args);
    let set = if let Some(file) = o.get("recovery-seed") {
        derive(&load_seed(file), &REQUIRED).verifying_keys()
    } else {
        let pubkey = hex::decode(required(&o, "pubkey")).unwrap_or_default();
        let mut keys = derive(&load_seed(&required(&o, "pq-seed")), &[AlgId::ML_DSA_87])
            .verifying_keys()
            .keys()
            .to_vec();
        keys.push(
            VerifyingKey::new(AlgId::ED25519, pubkey)
                .unwrap_or_else(|_| die("--pubkey is not 64 hex digits")),
        );
        VerifyingKeySet::new(keys).unwrap_or_else(|e| die(&format!("{e:?}")))
    };
    let bytes = set.to_bytes();
    if let Err(e) = parse_key_set(&bytes) {
        die(&e);
    }
    println!("{}", hex::encode(bytes));
}

/// The private keys a manifest is signed with, and the committed key set that must agree.
struct Signers {
    /// Makes `.sig`, and with the release keys the Ed25519 entry of the signature set.
    ed25519: Option<SigningKey>,
    /// The ML-DSA release key, or the whole recovery set.
    seeded: SigningKeySet,
    recovery: bool,
    /// Trusts only the set in --keyset.
    trusted: TrustedKeys,
}

impl Signers {
    fn from(o: &BTreeMap<String, String>) -> Signers {
        let recovery = o.contains_key("recovery-seed");
        if recovery && o.contains_key("pq-seed") {
            die("give --pq-seed or --recovery-seed, not both");
        }
        let (seed, algs) = if recovery {
            (required(o, "recovery-seed"), &REQUIRED[..])
        } else {
            (required(o, "pq-seed"), &[AlgId::ML_DSA_87][..])
        };
        if !recovery {
            required(o, "key");
        }
        Signers {
            ed25519: o
                .get("key")
                .map(|path| SigningKey::from_bytes(&load_seed(path))),
            seeded: derive(&load_seed(&seed), algs),
            recovery,
            trusted: TrustedKeys {
                release: Ok(read_key_set(&required(o, "keyset"))),
                recovery: None,
            },
        }
    }

    fn sigset(&self, bytes: &[u8]) -> Vec<u8> {
        let fail = |e| -> ! { die(&format!("couldn't sign: {e:?}")) };
        let set = self
            .seeded
            .sign(MANIFEST_DOMAIN, bytes)
            .unwrap_or_else(|e| fail(e));
        if self.recovery {
            return set.to_bytes();
        }
        let key = self.ed25519.as_ref().expect("checked in from");
        let message =
            signed_message(MANIFEST_DOMAIN, AlgId::ED25519, bytes).unwrap_or_else(|e| fail(e));
        let mut all = set.signatures().to_vec();
        all.push(
            Signature::new(AlgId::ED25519, key.sign(&message).to_bytes().to_vec())
                .unwrap_or_else(|e| fail(e)),
        );
        SignatureSet::new(all)
            .unwrap_or_else(|e| fail(e))
            .to_bytes()
    }
}

fn required(o: &BTreeMap<String, String>, name: &str) -> String {
    o.get(name)
        .cloned()
        .unwrap_or_else(|| die(&format!("--{name} is required")))
}

/// `--name value` pairs, with `--artifact` allowed more than once.
fn options(args: Vec<String>) -> (BTreeMap<String, String>, Vec<String>) {
    let (mut single, mut artifacts) = (BTreeMap::new(), Vec::new());
    let mut it = args.into_iter();
    while let Some(flag) = it.next() {
        let name = flag
            .strip_prefix("--")
            .unwrap_or_else(|| die(&format!("unexpected {flag}")));
        let value = it
            .next()
            .unwrap_or_else(|| die(&format!("--{name} needs a value")));
        if name == "artifact" {
            artifacts.push(value);
        } else {
            single.insert(name.to_string(), value);
        }
    }
    (single, artifacts)
}

fn sign(args: Vec<String>) {
    let (o, artifacts) = options(args);
    let get = |k: &str| required(&o, k);
    let signers = Signers::from(&o);
    let version = get("version");
    let released_at = o.get("released-at").map_or_else(now, |v| {
        v.parse().unwrap_or_else(|_| die("bad --released-at"))
    });
    let days: u64 = o.get("expires-in-days").map_or(30, |v| {
        v.parse().unwrap_or_else(|_| die("bad --expires-in-days"))
    });
    let mut map = BTreeMap::new();
    for spec in artifacts {
        let parts: Vec<&str> = spec.splitn(3, '=').collect();
        let [platform, url, path] = parts[..] else {
            die("--artifact is PLATFORM=URL=PATH")
        };
        // Each platform key takes its own kind of archive, and a release asset named for another
        // platform (`River-<v>-<key>.<ext>`) is refused: a typo in the key, or the Windows and
        // macOS zips given the wrong way round, would otherwise ship to every install of that
        // platform.
        const PLATFORMS: [&str; 4] = [
            "linux-x86_64",
            "linux-aarch64",
            "windows-x86_64",
            "macos-universal",
        ];
        let ext = match platform {
            "linux-x86_64" | "linux-aarch64" => ".tar.gz",
            "windows-x86_64" | "macos-universal" => ".zip",
            other => die(&format!(
                "unknown platform {other}: River installs ask for {}",
                PLATFORMS.join(", ")
            )),
        };
        for named in [url, path] {
            let file = named.rsplit(['/', '\\']).next().unwrap_or(named);
            if !file.ends_with(ext) {
                die(&format!(
                    "--artifact {platform}: {named} is not a {ext} file"
                ));
            }
            if file.to_ascii_lowercase().contains("unsigned") {
                die(&format!(
                    "--artifact {platform}: {named} is an unsigned build; sign the release asset"
                ));
            }
            if let Some(other) = PLATFORMS
                .iter()
                .find(|p| **p != platform && file.contains(**p))
            {
                die(&format!(
                    "--artifact {platform}: {named} is the {other} build"
                ));
            }
        }
        let bytes = fs::read(path).unwrap_or_else(|e| die(&format!("couldn't read {path}: {e}")));
        map.insert(
            platform.to_string(),
            Artifact {
                url: url.to_string(),
                sha256: hex::encode(Sha256::digest(&bytes)),
                size: bytes.len() as u64,
            },
        );
    }
    let manifest = Manifest {
        format: FORMAT,
        channel: o.get("channel").cloned().unwrap_or_else(|| "stable".into()),
        min_supported: o
            .get("min-supported")
            .cloned()
            .unwrap_or_else(|| "0.0.0".into()),
        version,
        sequence: o
            .get("sequence")
            .map_or_else(now, |v| v.parse().unwrap_or_else(|_| die("bad --sequence"))),
        released_at,
        expires_at: days
            .checked_mul(86_400)
            .and_then(|d| released_at.checked_add(d))
            .unwrap_or_else(|| die("--expires-in-days is too large")),
        notes: o.get("notes").cloned().unwrap_or_default(),
        artifacts: map,
    };
    write_signed(&manifest, &signers, &get("out"));
    println!(
        "signed river {} (sequence {})",
        manifest.version, manifest.sequence
    );
}

/// Sign `manifest`, check it the way the app and older installs do, and write the files into
/// `out`.
fn write_signed(manifest: &Manifest, signers: &Signers, out: &str) {
    let bytes = manifest.canonical_bytes();
    let sigset = signers.sigset(&bytes);
    // The same checks the app makes, so a manifest it would refuse is never written.
    if let Err(e) = verify_and_parse(&bytes, &sigset, &signers.trusted) {
        die(&format!(
            "nothing written: the manifest does not verify under --keyset: {e}"
        ));
    }
    let sig = signers.ed25519.as_ref().map(|key| {
        let sig = key.sign(&signed_bytes(&bytes)).to_bytes();
        if let Err(e) = verify_and_parse_legacy(&bytes, &sig, &key.verifying_key().to_bytes()) {
            die(&format!("nothing written: the .sig does not verify: {e}"));
        }
        sig
    });
    fs::create_dir_all(out).unwrap_or_else(|e| die(&format!("couldn't create {out}: {e}")));
    let write = |name: &str, bytes: &[u8]| {
        fs::write(format!("{out}/{name}"), bytes).unwrap_or_else(|e| die(&e.to_string()));
    };
    write("manifest.json", &bytes);
    write("manifest.json.sigset", &sigset);
    match sig {
        Some(sig) => write("manifest.json.sig", &sig),
        // Never beside a .sig of some earlier manifest.
        None => drop(fs::remove_file(format!("{out}/manifest.json.sig"))),
    }
}

fn resign(args: Vec<String>) {
    let (mut o, extra) = options_with_switches(args, &["allow-expired", "first-sigset"]);
    if !extra.is_empty() {
        die("resign takes no --artifact: it keeps the release's own");
    }
    let allow_expired = o.remove("allow-expired").is_some();
    let first_sigset = o.remove("first-sigset").is_some();
    if o.contains_key("recovery-seed") {
        die("resign uses the release keys; sign the release again with the recovery keys");
    }
    let get = |k: &str| required(&o, k);
    let signers = Signers::from(&o);
    let read = |k: &str| read_file(&get(k));
    // Only what these keys signed is signed again, so a manifest someone else put in place
    // cannot be given their signatures: with .sig alone, whoever could forge Ed25519 would get
    // the ML-DSA signature made for them.
    let refuse = |e| -> ! {
        die(&format!(
            "the current manifest does not verify under this key: {e}"
        ))
    };
    let bytes = read("manifest");
    let ed25519 = signers.ed25519.as_ref().expect("checked in from");
    let pubkey = ed25519.verifying_key().to_bytes();
    let mut manifest =
        verify_and_parse_legacy(&bytes, &read("sig"), &pubkey).unwrap_or_else(|e| refuse(e));
    if !first_sigset && let Err(e) = verify_and_parse(&bytes, &read("sigset"), &signers.trusted) {
        refuse(e);
    }
    let days: u64 = o.get("expires-in-days").map_or(30, |v| {
        v.parse().unwrap_or_else(|_| die("bad --expires-in-days"))
    });
    let now = now();
    if now > manifest.expires_at && !allow_expired {
        die(
            "the manifest has already expired; re-signing it automatically could bring back a \
             release that was replaced. Check it is the one that should be live, then use \
             --allow-expired",
        );
    }
    // The installs' own limit: a sequence this far ahead of the clock is refused, so this
    // clock is behind and anything signed now would be judged by a wrong idea of "now".
    if manifest.sequence > now.saturating_add(MAX_FUTURE_SKEW_SECS) {
        die("the manifest's sequence is more than a day ahead of this computer's clock");
    }
    let expires_at = days
        .checked_mul(86_400)
        .and_then(|d| now.checked_add(d))
        .unwrap_or_else(|| die("--expires-in-days is too large"));
    if expires_at <= manifest.expires_at {
        die("the new expiry would not be later than the current one; nothing to do");
    }
    let old_expiry = manifest.expires_at;
    manifest.expires_at = expires_at;
    write_signed(&manifest, &signers, &get("out"));
    println!(
        "re-signed river {} (sequence {}, expires_at {} -> {})",
        manifest.version, manifest.sequence, old_expiry, manifest.expires_at
    );
}

/// `--name value` pairs as in [`options`], plus flags in `switches` that take no value.
fn options_with_switches(
    args: Vec<String>,
    switches: &[&str],
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut rest = Vec::new();
    let mut found = BTreeMap::new();
    for a in args {
        match a.strip_prefix("--").filter(|n| switches.contains(n)) {
            Some(name) => {
                found.insert(name.to_string(), String::new());
            }
            None => rest.push(a),
        }
    }
    let (mut single, artifacts) = options(rest);
    single.extend(found);
    (single, artifacts)
}

/// Verify a manifest under `--keyset` (or `--recovery-keyset`), and its `.sig` under `--pubkey`
/// if given, or exit 1 saying why.
fn verified(o: &BTreeMap<String, String>) -> Manifest {
    let bytes = read_file(&required(o, "manifest"));
    let keys = TrustedKeys {
        release: Ok(read_key_set(&required(o, "keyset"))),
        recovery: o.get("recovery-keyset").map(|f| read_key_set(f)),
    };
    let sigset = read_file(&required(o, "sigset"));
    let manifest =
        verify_and_parse(&bytes, &sigset, &keys).unwrap_or_else(|e| die(&format!("invalid: {e}")));
    if o.contains_key("pubkey") || o.contains_key("sig") {
        let key: [u8; 32] = hex::decode(required(o, "pubkey"))
            .ok()
            .and_then(|b| b.try_into().ok())
            .unwrap_or_else(|| die("bad --pubkey"));
        if let Err(e) = verify_and_parse_legacy(&bytes, &read_file(&required(o, "sig")), &key) {
            die(&format!("invalid .sig, which older installs check: {e}"));
        }
    }
    manifest
}

fn times(args: Vec<String>) {
    let (o, _) = options(args);
    let m = verified(&o);
    println!("{} {}", m.expires_at, m.sequence);
}

fn verify(args: Vec<String>) {
    let (o, _) = options(args);
    let m = verified(&o);
    println!(
        "valid: river {} (sequence {}, {} artifacts)",
        m.version,
        m.sequence,
        m.artifacts.len()
    );
}

/// `check-key <hex>`: the same test the app applies to a key named by an update-key record.
fn check_key(args: Vec<String>) {
    let ok = match args.as_slice() {
        [hexkey] => <[u8; 32]>::try_from(hex::decode(hexkey).unwrap_or_default())
            .ok()
            .is_some_and(|k| usable_ed25519(&k)),
        _ => {
            eprintln!("usage: update_tool check-key <64 hex digits>");
            exit(2);
        }
    };
    if !ok {
        eprintln!("not an acceptable update-signing public key");
        exit(1);
    }
}

fn sign_record(args: Vec<String>) {
    let (o, _) = options_with_switches(args, &["withdraw"]);
    let withdraw = o.contains_key("withdraw");
    if withdraw == o.contains_key("keyset") {
        die("give --keyset <file> or --withdraw, one of the two");
    }
    let record = KeysRecord {
        version: required(&o, "version")
            .parse()
            .unwrap_or_else(|_| die("bad --version")),
        keys: o.get("keyset").map(|f| read_key_set(f)),
    };
    let shipped = keys::shipped_keys_version();
    if record.version <= shipped {
        die(&format!(
            "installs ignore a record unless its version is above keys_version, now {shipped}"
        ));
    }
    let recovery = read_key_set(&required(&o, "recovery-keyset"));
    let signer = derive(&load_seed(&required(&o, "recovery-seed")), &REQUIRED);
    let mut bytes = record.signed_bytes();
    let sigs = signer
        .sign(RECORD_DOMAIN, &bytes)
        .unwrap_or_else(|e| die(&format!("couldn't sign: {e:?}")));
    bytes.extend_from_slice(&sigs.to_bytes());
    match KeysRecord::open(&bytes, &recovery) {
        Ok(opened) if opened == record => {}
        Ok(_) => die("nothing written: the record does not read back as it was made"),
        Err(e) => die(&format!("nothing written: {e}")),
    }
    let out = required(&o, "out");
    fs::write(&out, bytes).unwrap_or_else(|e| die(&format!("couldn't write {out}: {e}")));
    describe_record(&record);
}

fn verify_record(args: Vec<String>) {
    let (o, _) = options(args);
    let recovery = read_key_set(&required(&o, "recovery-keyset"));
    let record = KeysRecord::open(&read_file(&required(&o, "record")), &recovery)
        .unwrap_or_else(|e| die(&format!("invalid: {e}")));
    describe_record(&record);
}

fn describe_record(record: &KeysRecord) {
    match &record.keys {
        Some(set) => println!(
            "update-keys record {}: trust key set {}",
            record.version,
            hex::encode(set.to_bytes())
        ),
        None => println!(
            "update-keys record {}: the release keys are withdrawn",
            record.version
        ),
    }
}

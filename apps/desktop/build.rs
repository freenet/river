//! Gives `river.exe` its icon and version information on Windows. Every other target skips
//! this, so Linux and macOS builds are unaffected (macOS gets its icon and version from the
//! `.app` bundle, see `packaging/package-macos.sh`).

/// The update settings read from the environment at build time are checked here, so a typo
/// fails the build instead of becoming "no key" (a build that silently cannot update).
fn check_update_settings() {
    for var in [
        "RIVER_UPDATE_KEYSET_HEX",
        "RIVER_UPDATE_RECOVERY_KEYSET_HEX",
        "RIVER_UPDATE_PUBKEY_HEX",
        "RIVER_UPDATE_MIN_VERSION",
        "RIVER_UPDATE_MIN_SEQUENCE",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }
    // An empty value is unset: an undefined `${{ vars.X }}` in a workflow expands to "".
    let set = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    if set("RIVER_UPDATE_PUBKEY_HEX").is_some() {
        panic!(
            "RIVER_UPDATE_PUBKEY_HEX is no longer read: a build trusts the key sets in \
             RIVER_UPDATE_KEYSET_HEX and RIVER_UPDATE_RECOVERY_KEYSET_HEX"
        );
    }
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    for (var, file) in [
        ("RIVER_UPDATE_KEYSET_HEX", "update-keyset.bin"),
        (
            "RIVER_UPDATE_RECOVERY_KEYSET_HEX",
            "update-recovery-keyset.bin",
        ),
    ] {
        let bytes = set(var).map_or_else(Vec::new, |text| key_set(var, &text));
        std::fs::write(out.join(file), bytes).expect("write the update keys");
    }
    if let Some(v) = set("RIVER_UPDATE_MIN_VERSION") {
        let parts: Vec<&str> = v.split('.').collect();
        if parts.len() != 3
            || !parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        {
            panic!("RIVER_UPDATE_MIN_VERSION must look like 0.1.0, got {v:?}");
        }
    }
    if let Some(n) = set("RIVER_UPDATE_MIN_SEQUENCE")
        && n.parse::<u64>().is_err()
    {
        panic!("RIVER_UPDATE_MIN_SEQUENCE must be a number, got {n:?}");
    }
}

/// The bytes of the key set `text` spells, refusing one that could not verify an update.
fn key_set(var: &str, text: &str) -> Vec<u8> {
    use freenet_crypto::{AlgId, VerifyingKeySet};
    let bytes = hex::decode(text).unwrap_or_else(|e| panic!("{var} is not hex: {e}"));
    let set = VerifyingKeySet::from_bytes(&bytes)
        .unwrap_or_else(|e| panic!("{var} is not a key set: {e:?}"));
    // `REQUIRED` in src/update/keys.rs, which checks the keys themselves.
    for alg in [AlgId::ED25519, AlgId::ML_DSA_87] {
        assert!(set.get(alg).is_some(), "{var} has no {alg} key");
    }
    bytes
}

fn main() {
    check_update_settings();
    println!("cargo:rerun-if-changed=packaging/icons/river.ico");
    #[cfg(windows)]
    windows_resource();
}

/// Embeds the icon and a VERSIONINFO resource. The version fields come from
/// `CARGO_PKG_VERSION` (the `[workspace.package]` version in `apps/Cargo.toml`), so they always
/// match `river --version` and the release tag.
#[cfg(windows)]
fn windows_resource() {
    // Build scripts run on the host, so check the target as well: this is a no-op if someone
    // ever cross-compiles a non-Windows target from Windows.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    // Name id 1: what Explorer shows, and what each window loads (`src/app_icon.rs`).
    res.set_icon_with_id("packaging/icons/river.ico", "1")
        .set("ProductName", "River")
        .set("FileDescription", "River")
        .set("CompanyName", "Freenet Project Inc")
        .set(
            "LegalCopyright",
            "Freenet Project Inc. Licensed under LGPL-3.0-only.",
        )
        .set("OriginalFilename", "river.exe")
        .set("InternalName", "river");
    // A build that silently ships without its icon and version would only be noticed by a
    // user, so fail instead.
    res.compile()
        .expect("embedding the Windows icon and version resource failed");
}

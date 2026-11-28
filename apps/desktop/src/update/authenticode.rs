//! Who signed a Windows exe, as Windows itself judges its Authenticode signature.
//!
//! The update key is River's trust anchor: an exe is unpacked only after its bytes matched the
//! SHA-256 in the signed manifest. This is a second check, so that someone holding only the
//! update key still cannot install an exe that River's developer did not sign: the new exe
//! must carry a signature Windows trusts, from the same organization as the running one.
//!
//! The signer is named by the leaf certificate's organization (O) and common name (CN), not by
//! the certificate itself. River is signed with Azure Artifact Signing, whose certificates last
//! three days and come from a rotating set of Microsoft intermediate CAs, so the certificate,
//! its issuer and its serial change with every release; the validated name does not. The
//! address fields (L, ST) are not compared either, so a move of the organization's address does
//! not stop every installed copy from updating.
//!
//! A change of the signing organization's O or CN does stop every installed copy from
//! updating (each would refuse the new exe and keep running the old one, with the reason in
//! the update panel); such a change needs a manual download, the same as a new macOS team.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::{
    GetLastError, HANDLE, TRUST_E_BAD_DIGEST, TRUST_E_NOSIGNATURE, TRUST_E_PROVIDER_UNKNOWN,
    TRUST_E_SUBJECT_FORM_UNKNOWN,
};
use windows_sys::Win32::Security::Cryptography::{
    CERT_CONTEXT, CERT_NAME_ATTR_TYPE, CertGetNameStringW, szOID_COMMON_NAME,
    szOID_ORGANIZATION_NAME,
};
use windows_sys::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
    WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE, WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE,
    WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvSignerFromChain,
    WTHelperProvDataFromStateData, WinVerifyTrust,
};

/// The organization a trusted Authenticode signature names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signer {
    pub organization: String,
    pub common_name: String,
}

impl std::fmt::Display for Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.common_name, self.organization)
    }
}

/// `Ok(None)`: `exe` carries no signature. `Ok(Some)`: a signature Windows trusts, and who it
/// names. `Err`: a signature Windows does not trust (broken, expired without a timestamp, from
/// an untrusted root), or one it could not check.
///
/// Revocation is not checked (the exe's bytes are already pinned by the signed manifest, and a
/// revocation server that cannot be reached must not stop updates). The first try uses only
/// what this computer already has, so the usual case touches no network (this also runs when
/// River starts). Only if that fails for a reason other than the file itself does a second
/// try let Windows fetch a missing root or intermediate the way it normally does: forbidding that
/// would refuse every update on a machine that has not yet seen Microsoft's code-signing root,
/// and the same call judges the running exe, so such a machine would never update at all.
pub fn signer_of(exe: &Path) -> Result<Option<Signer>, String> {
    match verify_file(exe, true) {
        // The file itself is unsigned, unreadable or changed since signing: fetching cannot
        // help. Anything else (CERT_E_UNTRUSTEDROOT, CERT_E_CHAINING, or whatever another
        // Windows build answers when the cache is not enough) gets the second try, since a
        // wrong refusal here stops that machine from ever updating.
        Err((TRUST_E_NOSIGNATURE | TRUST_E_BAD_DIGEST, why)) => Err(why),
        Err(_) => verify_file(exe, false).map_err(|(_, why)| why),
        Ok(found) => Ok(found),
    }
}

/// One WinVerifyTrust of `exe`; `cache_only` forbids fetching anything. The error carries
/// WinVerifyTrust's status.
fn verify_file(exe: &Path, cache_only: bool) -> Result<Option<Signer>, (i32, String)> {
    let wide: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: wide.as_ptr(),
        hFile: std::ptr::null_mut(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    // SAFETY: WINTRUST_DATA is a plain C struct; all-zero is its documented starting state.
    let mut data: WINTRUST_DATA = unsafe { std::mem::zeroed() };
    data.cbStruct = size_of::<WINTRUST_DATA>() as u32;
    data.dwUIChoice = WTD_UI_NONE;
    data.fdwRevocationChecks = WTD_REVOKE_NONE;
    data.dwUnionChoice = WTD_CHOICE_FILE;
    data.Anonymous = WINTRUST_DATA_0 { pFile: &mut file };
    data.dwStateAction = WTD_STATEACTION_VERIFY;
    // WTD_REVOKE_NONE only stops checks beyond the policy's own; this stops those too.
    data.dwProvFlags = WTD_REVOCATION_CHECK_NONE;
    if cache_only {
        data.dwProvFlags |= WTD_CACHE_ONLY_URL_RETRIEVAL;
    }
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data` and `file` (and `wide`, which `file` points into) outlive both calls; the
    // state WinVerifyTrust keeps in `data.hWVTStateData` is released by the CLOSE call below,
    // which runs whatever the first call returned.
    let status = unsafe {
        WinVerifyTrust(
            std::ptr::null_mut(),
            &mut action,
            (&mut data as *mut WINTRUST_DATA).cast::<c_void>(),
        )
    };
    let result = match status {
        0 => unsafe { signer_from_state(data.hWVTStateData) }
            .map(Some)
            .ok_or_else(|| {
                (
                    0,
                    "Windows trusted the signature but did not say who made it".into(),
                )
            }),
        // Windows also answers NOSIGNATURE for a file it could not read; only these reasons
        // mean the file is there and unsigned (Microsoft's documented way to tell them apart).
        TRUST_E_NOSIGNATURE => {
            // SAFETY: no other call has run on this thread since WinVerifyTrust.
            let why = unsafe { GetLastError() } as i32;
            if [
                TRUST_E_NOSIGNATURE,
                TRUST_E_SUBJECT_FORM_UNKNOWN,
                TRUST_E_PROVIDER_UNKNOWN,
            ]
            .contains(&why)
            {
                Ok(None)
            } else {
                Err((
                    TRUST_E_NOSIGNATURE,
                    format!(
                        "Windows could not read its signature (error {:#010x})",
                        why as u32
                    ),
                ))
            }
        }
        other => Err((
            other,
            format!(
                "Windows does not trust its signature (error {:#010x})",
                other as u32
            ),
        )),
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: as above; CLOSE only frees the state the VERIFY call allocated.
    unsafe {
        WinVerifyTrust(
            std::ptr::null_mut(),
            &mut action,
            (&mut data as *mut WINTRUST_DATA).cast::<c_void>(),
        );
    }
    result
}

/// The signer's O and CN from the state of a successful verification.
///
/// # Safety
/// `state` is the `hWVTStateData` of a WinVerifyTrust VERIFY call that returned 0 and has not
/// been closed.
unsafe fn signer_from_state(state: HANDLE) -> Option<Signer> {
    // SAFETY: the provider data and signer belong to `state`, which the caller keeps open.
    unsafe {
        let prov = WTHelperProvDataFromStateData(state);
        if prov.is_null() {
            return None;
        }
        let sgnr = WTHelperGetProvSignerFromChain(prov, 0, 0, 0);
        if sgnr.is_null() || (*sgnr).csCertChain == 0 || (*sgnr).pasCertChain.is_null() {
            return None;
        }
        let leaf = (*(*sgnr).pasCertChain).pCert;
        if leaf.is_null() {
            return None;
        }
        let organization = name_attr(leaf, szOID_ORGANIZATION_NAME)?;
        let common_name = name_attr(leaf, szOID_COMMON_NAME)?;
        Some(Signer {
            organization,
            common_name,
        })
    }
}

/// The first subject attribute `oid` of `cert`, or None when it has none.
///
/// # Safety
/// `cert` is a live certificate context.
unsafe fn name_attr(cert: *const CERT_CONTEXT, oid: windows_sys::core::PCSTR) -> Option<String> {
    let mut buf = [0u16; 512];
    // SAFETY: `buf` is as long as the length passed; the result counts the terminating NUL.
    let n = unsafe {
        CertGetNameStringW(
            cert,
            CERT_NAME_ATTR_TYPE,
            0,
            oid.cast::<c_void>(),
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
    } as usize;
    // A result that fills the buffer may have been cut short.
    if n <= 1 || n >= buf.len() {
        return None;
    }
    let s = String::from_utf16(&buf[..n - 1]).ok()?;
    (!s.trim().is_empty()).then_some(s)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::update::unpack::testexe;

    /// A program the Windows runners carry with an embedded (not catalog) Microsoft signature.
    /// System32 binaries are catalog-signed, which a file check does not see.
    fn signed_program() -> Option<std::path::PathBuf> {
        let pf = std::env::var_os("ProgramFiles").map(std::path::PathBuf::from)?;
        [
            pf.join("PowerShell").join("7").join("pwsh.exe"),
            pf.join("Microsoft Visual Studio")
                .join("Installer")
                .join("vswhere.exe"),
        ]
        .into_iter()
        .find(|p| p.is_file())
    }

    pub fn signed_or_skip() -> Option<std::path::PathBuf> {
        let found = signed_program();
        // On CI a missing program means the test proved nothing, so fail rather than pass.
        assert!(
            found.is_some() || std::env::var_os("CI").is_none(),
            "no embedded-signed program found on this CI runner"
        );
        found
    }

    #[test]
    fn an_unsigned_exe_has_no_signer() {
        assert_eq!(signer_of(&testexe::build("0.1.0")), Ok(None));
    }

    #[test]
    fn a_signed_exe_names_its_organization_and_a_changed_byte_breaks_it() {
        let Some(program) = signed_or_skip() else {
            return;
        };
        let signer = signer_of(&program)
            .unwrap_or_else(|e| panic!("{program:?}: {e}"))
            .unwrap_or_else(|| panic!("{program:?} has no signature"));
        assert_eq!(signer.organization, "Microsoft Corporation", "{signer:?}");
        assert!(!signer.common_name.is_empty());

        // A copy is judged by its bytes, not its location.
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("copy.exe");
        std::fs::copy(&program, &copy).unwrap();
        assert_eq!(signer_of(&copy), Ok(Some(signer)));

        // One byte changed in the signed code: Windows refuses it.
        let mut bytes = std::fs::read(&copy).unwrap();
        let mid = bytes.len() / 3;
        bytes[mid] ^= 0xff;
        let tampered = dir.path().join("tampered.exe");
        std::fs::write(&tampered, &bytes).unwrap();
        let err = signer_of(&tampered).unwrap_err();
        assert!(err.contains("does not trust"), "{err}");
    }

    /// A real River release, signed by Azure Artifact Signing: the `other-platforms` job
    /// downloads one into `RIVER_SIGNED_RELEASE_EXE` (apps.yml), so the check is proved against
    /// the chain River's releases actually carry, not only against Microsoft's own programs.
    ///
    /// Required where `RIVER_REQUIRE_SIGNED_RELEASE_EXE` is set (the `other-platforms` job, at
    /// job level, so deleting the fetch step fails rather than skips); other runs of the tests,
    /// such as the release build's, skip it.
    #[test]
    fn a_river_release_is_signed_by_freenet() {
        let exe = std::env::var_os("RIVER_SIGNED_RELEASE_EXE");
        assert!(
            exe.is_some()
                || std::env::var_os("RIVER_REQUIRE_SIGNED_RELEASE_EXE")
                    .is_none_or(|v| v.is_empty()),
            "this job must set RIVER_SIGNED_RELEASE_EXE"
        );
        let Some(exe) = exe else {
            return;
        };
        let signer = signer_of(Path::new(&exe))
            .unwrap_or_else(|e| panic!("{exe:?}: {e}"))
            .unwrap_or_else(|| panic!("{exe:?} has no signature"));
        assert_eq!(
            signer,
            Signer {
                organization: "Freenet Project Inc".into(),
                common_name: "Freenet Project Inc".into(),
            }
        );
    }

    #[test]
    fn a_missing_file_is_an_error_not_unsigned() {
        let dir = tempfile::tempdir().unwrap();
        assert!(signer_of(&dir.path().join("nothing.exe")).is_err());
    }
}

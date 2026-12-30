//! Private directory preparation and OS-level ACL hardening for privileged
//! service directories (`%ProgramData%\PPVPN\core\state` on Windows,
//! `/Library/Application Support/PPVPN/core/state` on macOS).
//!
//! Security invariants:
//! - Rejects symlinks and Windows NTFS reparse points/junctions before touching
//!   permissions so an unprivileged user cannot redirect `SYSTEM` DACL writes
//!   through a pre-created `%ProgramData%` junction.
//! - On Windows, applies the protected DACL `D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)`
//!   in-process via Win32 `SetNamedSecurityInfoW` without spawning `icacls.exe`
//!   or searching `%PATH%`.
//! - Emits stable leading error codes (`CORE_STATE_DIR_FAILED`,
//!   `CORE_STATE_ACL_FAILED`) so UI diagnostics report the exact failure reason
//!   at `stage=create` without leaking local filesystem paths.

use anyhow::{anyhow, Result};
use std::path::Path;

pub const CODE_STATE_DIR_FAILED: &str = "CORE_STATE_DIR_FAILED";
pub const CODE_STATE_ACL_FAILED: &str = "CORE_STATE_ACL_FAILED";

/// Prepares `state` and hardens both its parent (`...\core`) and `state` itself
/// so only `SYSTEM` and `Administrators` (or `0700` owner on Unix) can access them.
pub(crate) fn prepare_state_dir(state: &Path) -> Result<()> {
    let parent = state
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| anyhow!("{CODE_STATE_DIR_FAILED}: invalid core state path"))?;

    create_plain_dir_all(parent)?;
    harden_permissions(parent)?;
    create_plain_dir_all(state)?;
    harden_permissions(state)?;
    Ok(())
}

fn create_plain_dir_all(path: &Path) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        validate_plain_dir_metadata(&meta, CODE_STATE_DIR_FAILED)?;
    } else {
        std::fs::create_dir_all(path)
            .map_err(|err| anyhow!("{CODE_STATE_DIR_FAILED}: create directory failed: {err}"))?;
    }
    ensure_plain_dir(path, CODE_STATE_DIR_FAILED)
}

fn ensure_plain_dir(path: &Path, code: &str) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|err| anyhow!("{code}: inspect directory metadata failed: {err}"))?;
    validate_plain_dir_metadata(&meta, code)
}

fn validate_plain_dir_metadata(meta: &std::fs::Metadata, code: &str) -> Result<()> {
    if meta.file_type().is_symlink() {
        return Err(anyhow!("{code}: directory must not be a symbolic link"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use winapi::um::winnt::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(anyhow!("{code}: directory must not be a reparse point"));
        }
    }
    if !meta.is_dir() {
        return Err(anyhow!("{code}: target path is not a directory"));
    }
    Ok(())
}

/// Applies a protected `SYSTEM` + `Administrators` full-control DACL to `path`
/// in-process using Win32 security APIs (`D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)`).
#[cfg(windows)]
pub(crate) fn harden_permissions(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use winapi::shared::sddl::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use winapi::shared::winerror::ERROR_SUCCESS;
    use winapi::um::accctrl::SE_FILE_OBJECT;
    use winapi::um::aclapi::SetNamedSecurityInfoW;
    use winapi::um::securitybaseapi::GetSecurityDescriptorDacl;
    use winapi::um::winbase::LocalFree;
    use winapi::um::winnt::{
        DACL_SECURITY_INFORMATION, PACL, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };

    struct DescriptorGuard(PSECURITY_DESCRIPTOR);
    impl Drop for DescriptorGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
                unsafe {
                    LocalFree(self.0.cast());
                }
            }
        }
    }

    ensure_plain_dir(path, CODE_STATE_ACL_FAILED)?;

    let sddl: Vec<u16> = std::ffi::OsStr::new("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut name: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut raw_sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated UTF-16; `raw_sd` is freed by `DescriptorGuard`.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut raw_sd,
            ptr::null_mut(),
        )
    };
    if ok == 0 || raw_sd.is_null() {
        let err = std::io::Error::last_os_error();
        return Err(anyhow!(
            "{CODE_STATE_ACL_FAILED}: build private DACL descriptor failed: {err}"
        ));
    }
    let _guard = DescriptorGuard(raw_sd);

    let mut dacl_present: i32 = 0;
    let mut dacl: PACL = ptr::null_mut();
    let mut dacl_defaulted: i32 = 0;
    // SAFETY: `raw_sd` is valid for the lifetime of `_guard`; `dacl` points inside `raw_sd`.
    let has_dacl = unsafe {
        GetSecurityDescriptorDacl(raw_sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted)
    };
    if has_dacl == 0 || dacl_present == 0 || dacl.is_null() {
        let err = std::io::Error::last_os_error();
        return Err(anyhow!(
            "{CODE_STATE_ACL_FAILED}: extract private DACL failed: {err}"
        ));
    }

    // Re-check right before `SetNamedSecurityInfoW` to narrow any swap window.
    ensure_plain_dir(path, CODE_STATE_ACL_FAILED)?;

    // SAFETY: `name` is NUL-terminated writable UTF-16 and `dacl` remains valid until `_guard` drops.
    let status = unsafe {
        SetNamedSecurityInfoW(
            name.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl,
            ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(anyhow!(
            "{CODE_STATE_ACL_FAILED}: SetNamedSecurityInfoW failed with win32 error {status}"
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn harden_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    ensure_plain_dir(path, CODE_STATE_ACL_FAILED)?;
    let mut permissions = std::fs::metadata(path)
        .map_err(|err| anyhow!("{CODE_STATE_ACL_FAILED}: read permissions failed: {err}"))?
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(path, permissions)
        .map_err(|err| anyhow!("{CODE_STATE_ACL_FAILED}: set 0700 permissions failed: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "ppvpn-svc-acl-{label}-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            #[cfg(windows)]
            restore_unprotected_dacl_recursive(&self.0);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(windows)]
    fn restore_unprotected_dacl_recursive(path: &Path) {
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;
        use winapi::um::accctrl::SE_FILE_OBJECT;
        use winapi::um::aclapi::SetNamedSecurityInfoW;
        use winapi::um::winnt::{DACL_SECURITY_INFORMATION, UNPROTECTED_DACL_SECURITY_INFORMATION};

        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                restore_unprotected_dacl_recursive(&entry.path());
            }
        }
        let mut wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let _ = SetNamedSecurityInfoW(
                wide.as_mut_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            );
        }
    }

    #[test]
    fn prepare_state_dir_creates_and_hardens_fresh_and_existing_trees() {
        #[cfg(windows)]
        if !current_token_is_admin() {
            // Non-elevated local shells lack `Administrators` membership once
            // inherited ACEs are stripped; elevated CI runs the full check.
            return;
        }

        let tmp = TempDir::new("prepare");
        let core_dir = tmp.path().join("core");
        let state_dir = core_dir.join("state");

        // 1. Fresh tree creation + hardening.
        prepare_state_dir(&state_dir).expect("fresh prepare_state_dir");
        assert!(core_dir.is_dir());
        assert!(state_dir.is_dir());
        assert_dir_hardened(&core_dir);
        assert_dir_hardened(&state_dir);

        // 2. Pre-existing `state` directory re-hardening idempotency.
        let marker = state_dir.join("marker.txt");
        std::fs::write(&marker, b"ok").expect("admin/owner write inside hardened state dir");
        prepare_state_dir(&state_dir).expect("idempotent prepare_state_dir");
        assert_eq!(std::fs::read(&marker).unwrap(), b"ok");
        assert_dir_hardened(&core_dir);
        assert_dir_hardened(&state_dir);
    }

    #[test]
    fn prepare_state_dir_reports_stable_code_when_target_is_a_file() {
        let tmp = TempDir::new("not-dir");
        let blocker = tmp.path().join("core");
        std::fs::write(&blocker, b"not a directory").unwrap();

        let err = prepare_state_dir(&blocker.join("state"))
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("CORE_STATE_DIR_FAILED:"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_core_or_state_dir_is_rejected_without_touching_target() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let tmp = TempDir::new("symlink");
        let victim = tmp.path().join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let linked_core = tmp.path().join("core");
        symlink(&victim, &linked_core).unwrap();

        let err = prepare_state_dir(&linked_core.join("state"))
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("CORE_STATE_DIR_FAILED:"),
            "unexpected error: {err}"
        );
        let victim_mode = std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            victim_mode, 0o755,
            "symlink target permissions must stay untouched"
        );

        let err_acl = harden_permissions(&linked_core).unwrap_err().to_string();
        assert!(
            err_acl.starts_with("CORE_STATE_ACL_FAILED:"),
            "unexpected acl error: {err_acl}"
        );
    }

    #[cfg(unix)]
    fn assert_dir_hardened(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{} mode was {:o}", dir.display(), mode);
    }

    #[cfg(windows)]
    fn current_token_is_admin() -> bool {
        use std::ptr;
        use winapi::um::securitybaseapi::{
            AllocateAndInitializeSid, CheckTokenMembership, FreeSid,
        };
        use winapi::um::winnt::{
            DOMAIN_ALIAS_RID_ADMINS, PSID, SECURITY_BUILTIN_DOMAIN_RID, SECURITY_NT_AUTHORITY,
            SID_IDENTIFIER_AUTHORITY,
        };

        unsafe {
            let mut nt_authority = SID_IDENTIFIER_AUTHORITY {
                Value: SECURITY_NT_AUTHORITY,
            };
            let mut admins_sid: PSID = ptr::null_mut();
            if AllocateAndInitializeSid(
                &mut nt_authority,
                2,
                SECURITY_BUILTIN_DOMAIN_RID,
                DOMAIN_ALIAS_RID_ADMINS,
                0,
                0,
                0,
                0,
                0,
                0,
                &mut admins_sid,
            ) == 0
            {
                return false;
            }
            let mut is_member: i32 = 0;
            let ok = CheckTokenMembership(ptr::null_mut(), admins_sid, &mut is_member);
            FreeSid(admins_sid);
            ok != 0 && is_member != 0
        }
    }

    #[cfg(windows)]
    fn assert_dir_hardened(dir: &Path) {
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;
        use winapi::shared::winerror::{ERROR_ACCESS_DENIED, ERROR_SUCCESS};
        use winapi::um::accctrl::SE_FILE_OBJECT;
        use winapi::um::aclapi::GetNamedSecurityInfoW;
        use winapi::um::errhandlingapi::GetLastError;
        use winapi::um::fileapi::{CreateFileW, CREATE_ALWAYS};
        use winapi::um::handleapi::{CloseHandle, INVALID_HANDLE_VALUE};
        use winapi::um::processthreadsapi::{GetCurrentProcess, OpenProcessToken};
        use winapi::um::securitybaseapi::{
            AllocateAndInitializeSid, CreateRestrictedToken, FreeSid, GetSecurityDescriptorControl,
            ImpersonateLoggedOnUser, RevertToSelf,
        };
        use winapi::um::winbase::LocalFree;
        use winapi::um::winnt::{
            DACL_SECURITY_INFORMATION, DISABLE_MAX_PRIVILEGE, DOMAIN_ALIAS_RID_ADMINS,
            FILE_ATTRIBUTE_NORMAL, GENERIC_READ, GENERIC_WRITE, HANDLE, PACL, PSECURITY_DESCRIPTOR,
            PSID, SECURITY_BUILTIN_DOMAIN_RID, SECURITY_DESCRIPTOR_CONTROL,
            SECURITY_LOCAL_SYSTEM_RID, SECURITY_NT_AUTHORITY, SE_DACL_PROTECTED,
            SID_AND_ATTRIBUTES, SID_IDENTIFIER_AUTHORITY, TOKEN_DUPLICATE, TOKEN_QUERY,
        };

        // 1. Verify `SE_DACL_PROTECTED` is set on the directory's security descriptor.
        let wide_dir: Vec<u16> = dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let mut dacl: PACL = ptr::null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
            let status = GetNamedSecurityInfoW(
                wide_dir.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut dacl,
                ptr::null_mut(),
                &mut sd,
            );
            assert_eq!(status, ERROR_SUCCESS, "GetNamedSecurityInfoW failed");
            let mut control: SECURITY_DESCRIPTOR_CONTROL = 0;
            let mut revision: u32 = 0;
            assert_ne!(
                GetSecurityDescriptorControl(sd, &mut control, &mut revision),
                0
            );
            LocalFree(sd.cast());
            assert_ne!(
                control & SE_DACL_PROTECTED,
                0,
                "{} DACL must have SE_DACL_PROTECTED set",
                dir.display()
            );
        }

        // 2. Verify a restricted non-admin UAC token is denied file creation/read inside `dir`.
        let probe_file = dir.join("unprivileged-probe.tmp");
        let wide_probe: Vec<u16> = probe_file
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        std::thread::scope(|scope| {
            scope
                .spawn(|| unsafe {
                    let mut proc_token: HANDLE = ptr::null_mut();
                    assert_ne!(
                        OpenProcessToken(
                            GetCurrentProcess(),
                            TOKEN_DUPLICATE | TOKEN_QUERY,
                            &mut proc_token
                        ),
                        0
                    );
                    let mut nt_authority = SID_IDENTIFIER_AUTHORITY {
                        Value: SECURITY_NT_AUTHORITY,
                    };
                    let mut admins_sid: PSID = ptr::null_mut();
                    assert_ne!(
                        AllocateAndInitializeSid(
                            &mut nt_authority,
                            2,
                            SECURITY_BUILTIN_DOMAIN_RID,
                            DOMAIN_ALIAS_RID_ADMINS,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            &mut admins_sid,
                        ),
                        0
                    );
                    let mut system_sid: PSID = ptr::null_mut();
                    assert_ne!(
                        AllocateAndInitializeSid(
                            &mut nt_authority,
                            1,
                            SECURITY_LOCAL_SYSTEM_RID,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            &mut system_sid,
                        ),
                        0
                    );
                    let mut disable = [
                        SID_AND_ATTRIBUTES {
                            Sid: admins_sid,
                            Attributes: 0,
                        },
                        SID_AND_ATTRIBUTES {
                            Sid: system_sid,
                            Attributes: 0,
                        },
                    ];
                    let mut restricted: HANDLE = ptr::null_mut();
                    assert_ne!(
                        CreateRestrictedToken(
                            proc_token,
                            DISABLE_MAX_PRIVILEGE,
                            disable.len() as u32,
                            disable.as_mut_ptr(),
                            0,
                            ptr::null_mut(),
                            0,
                            ptr::null_mut(),
                            &mut restricted,
                        ),
                        0
                    );
                    FreeSid(system_sid);
                    FreeSid(admins_sid);
                    CloseHandle(proc_token);

                    assert_ne!(ImpersonateLoggedOnUser(restricted), 0);
                    let handle = CreateFileW(
                        wide_probe.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        ptr::null_mut(),
                        CREATE_ALWAYS,
                        FILE_ATTRIBUTE_NORMAL,
                        ptr::null_mut(),
                    );
                    let err = GetLastError();
                    RevertToSelf();
                    if handle != INVALID_HANDLE_VALUE {
                        CloseHandle(handle);
                    }
                    CloseHandle(restricted);
                    assert_eq!(
                        handle, INVALID_HANDLE_VALUE,
                        "non-admin token must not create files in hardened directory"
                    );
                    assert_eq!(err, ERROR_ACCESS_DENIED);
                })
                .join()
                .unwrap();
        });
    }
}

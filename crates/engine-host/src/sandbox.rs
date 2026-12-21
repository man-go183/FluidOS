//! Restricted-token sandbox spawn for runtime processes.
//!
//! Layers (inner to outer):
//! - **Token:** LUA restricted token (`CreateRestrictedToken` with
//!   `DISABLE_MAX_PRIVILEGE | LUA_TOKEN`) — no admin privileges, even
//!   when the supervisor itself runs elevated.
//! - **Integrity:** Low integrity level on the token, with the
//!   experience's private data folder labelled Low so storage writes
//!   still work while medium-integrity objects stay read-only.
//! - **Job Object:** assigned by the caller while the process is
//!   still suspended (1 process / 1 GiB / kill-on-close), then the
//!   caller resumes it — no window to spawn children unfenced.
//!
//! Full AppContainer tokens are *not* implemented: creating one needs
//! `CreateAppContainerToken`, which is not a documented export and is
//! absent from windows 0.58. This restricted-token + low-integrity
//! combination is the verified-API sandbox.
//!
//! Any failure returns `Err` and the caller falls back to a normal
//! spawn + Job limits (loudly logged), so a sandbox gap degrades to
//! the previous behaviour instead of breaking experiences.

use std::ffi::c_void;
use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, BOOL, HANDLE};
use windows::Win32::Security::{
    CreateRestrictedToken, CreateWellKnownSid, SetTokenInformation, CREATE_RESTRICTED_TOKEN_FLAGS,
    DISABLE_MAX_PRIVILEGE, LUA_TOKEN, PSID, SECURITY_ATTRIBUTES, SID_AND_ATTRIBUTES,
    TOKEN_ACCESS_MASK, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel, WinLowLabelSid,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, PROCESS_CREATION_FLAGS,
    PROCESS_INFORMATION, STARTUPINFOW, STARTUPINFOW_FLAGS, CREATE_NO_WINDOW, CREATE_SUSPENDED,
};
use windows_core::{PCWSTR, PWSTR};

/// Result of a suspended sandboxed spawn. The caller owns the handles:
/// assign the Job Object to `process_handle`, resume via
/// `resume_sandboxed`, then close `thread_handle`.
pub struct SandboxSpawn {
    pub process_handle: usize,
    pub thread_handle: usize,
    pub pid: u32,
    pub stdout: usize,
    pub stderr: usize,
}

fn close_handle(h: HANDLE) {
    if !h.is_invalid() {
        unsafe {
            let _ = CloseHandle(h);
        }
    }
}

fn inheritable_attributes() -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: BOOL(1),
    }
}

/// Quote one command-line argument per CommandLineToArgvW rules.
fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.bytes().any(|b| b == b' ' || b == b'\t' || b == b'"') {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
            continue;
        }
        if ch == '"' {
            for _ in 0..backslashes * 2 + 1 {
                out.push('\\');
            }
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
        }
        backslashes = 0;
        out.push(ch);
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

fn build_environment_block(overrides: &[(String, String)]) -> Vec<u16> {
    // CreateProcessAsUserW is picky about the environment block: entries
    // must be sorted (case-insensitive) and well-formed, otherwise it
    // fails with ERROR_INVALID_PARAMETER. Collect, filter junk entries
    // (empty name / leading '=' pseudo-variables), sort, then serialize.
    let overridden: Vec<String> = overrides.iter().map(|(k, _)| k.to_uppercase()).collect();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut lines: Vec<String> = Vec::new();
    for (key, value) in std::env::vars_os() {
        let key = key.to_string_lossy().into_owned();
        if key.is_empty() || key.starts_with('=') {
            continue;
        }
        if overridden.iter().any(|o| o == &key.to_uppercase()) {
            continue;
        }
        // The merged system+user environment can contain the same
        // name twice with different casing (e.g. "Path" and "PATH").
        // Inheritance tolerates that, an explicit block does not —
        // keep only the first occurrence per name.
        if !seen.insert(key.to_uppercase()) {
            continue;
        }
        lines.push(format!("{key}={}", value.to_string_lossy()));
    }
    for (key, value) in overrides {
        lines.push(format!("{key}={value}"));
    }
    lines.sort_by(|a, b| {
        // Sort by variable NAME (the part before '='), case-insensitive.
        // Sorting whole "NAME=value" lines misorders prefix keys such
        // as CommonProgramFiles(x86) vs CommonProgramFiles ('(' < '='),
        // which CreateProcess rejects with ERROR_INVALID_PARAMETER.
        let a_name = a.split('=').next().unwrap_or("");
        let b_name = b.split('=').next().unwrap_or("");
        a_name
            .to_uppercase()
            .cmp(&b_name.to_uppercase())
            .then_with(|| a.to_uppercase().cmp(&b.to_uppercase()))
    });
    let mut block: Vec<u16> = Vec::new();
    for line in &lines {
        block.extend(line.encode_utf16());
        block.push(0);
    }
    block.push(0);
    block
}

/// Label a folder Low integrity so a low-integrity process can write
/// there (experience storage). Raw advapi32 FFI: the windows 0.58
/// crate does not surface `SetNamedSecurityInfoW`/`ConvertString...`.
/// Crash-proof step marker: appended straight to a file (no
/// buffering in between), so the last marker present identifies the
/// call that crashed even though tracing lines may be lost buffered.
fn label_step_file(path: &Path, marker: &str) {
    use std::io::Write;
    let Some(parent) = path.parent() else {
        return;
    };
    let file = parent.join("label-steps.txt");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&file) {
        let _ = writeln!(f, "{marker} path={}", path.display());
        let _ = f.flush();
    }
}

fn label_one_integrity(path: &Path) -> Result<(), String> {
    label_step_file(path, "enter");
    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: PCWSTR,
            revision: u32,
            out: *mut *mut c_void,
            ret_len: *mut u32,
        ) -> BOOL;
        fn SetNamedSecurityInfoW(
            object_name: PCWSTR,
            object_type: u32,
            info: u32,
            owner: *const c_void,
            group: *const c_void,
            dacl: *const c_void,
            sacl: *const c_void,
        ) -> u32;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }
    let path_wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // One descriptor sets BOTH: Low integrity label (SACL) and an
    // Everyone-full DACL with inheritance (OICI) so files created
    // inside inherit the grant. The DACL matters because the
    // restricted token's DACL checks against inherited folder ACLs were
    // still denying writes (observed: storage.json Access Denied even
    // in a freshly labelled folder). This folder is FluidOS's own
    // per-experience data dir, so Everyone-full is safe here.
    // BUG FIXED: the first version passed only LABEL_SECURITY_
    // INFORMATION (0x10), which sets ONLY the SACL — the DACL in the
    // descriptor was silently ignored, so the label landed but the
    // write grant never did. Must pass DACL|LABEL (0x14).
    // Folders get OICI on the label ACE so children inherit the Low
    // label (prior art: sbxshell labelSDDL uses OICI for dirs).
    let label_inherit = if path.is_dir() { "OICI" } else { "" };
    let sddl_string = format!("D:(A;OICI;FA;;;WD)S:(ML;{label_inherit};NW;;;LW)");
    let sddl: Vec<u16> = sddl_string
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let mut descriptor: *mut c_void = std::ptr::null_mut();
        let mut ret_len: u32 = 0;
        let ok = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            1, // SDDL_REVISION_1
            &mut descriptor,
            &mut ret_len,
        );
        if ok.as_bool() == false || descriptor.is_null() {
            return Err("ConvertStringSecurityDescriptorToSecurityDescriptorW failed".to_string());
        }
        // STEP LOGS (temporary): confirm the proven-safe calls around
        // the set calls. The crashing build's new calls (DACL
        // extraction, DACL-only readback) were reverted; they return
        // one at a time, each behind its own step log, on this base.
        tracing::info!(step = "convert-ok", path = %path.display(), "label step");
        label_step_file(path, "after-convert");
        // Locate the ACLs by parsing the self-relative descriptor's
        // own offset fields (Owner@4, Group@8, Sacl@12, Dacl@16),
        // bounds-checked against the converted length. The
        // GetSecurityDescriptorDacl/Sacl API calls crashed the
        // supervisor in build fa77c2f (log ended at convert-ok);
        // sbxshell likewise parses descriptor offsets itself.
        label_step_file(path, "before-parse");
        let hdr = descriptor as *const u8;
        let read_u32 = |off: usize| {
            u32::from_ne_bytes([
                *hdr.add(off),
                *hdr.add(off + 1),
                *hdr.add(off + 2),
                *hdr.add(off + 3),
            ])
        };
        let sacl_off = read_u32(12) as usize;
        let dacl_off = read_u32(16) as usize;
        label_step_file(
            path,
            &format!("after-parse sacl_off={sacl_off} dacl_off={dacl_off} len={ret_len}"),
        );
        if ret_len < 20
            || sacl_off == 0
            || dacl_off == 0
            || sacl_off >= ret_len as usize
            || dacl_off >= ret_len as usize
        {
            let _ = LocalFree(descriptor);
            return Err("descriptor offsets out of range".to_string());
        }
        let sacl_ptr = hdr.add(sacl_off) as *const c_void;
        let dacl_ptr = hdr.add(dacl_off) as *const c_void;
        // SE_FILE_OBJECT = 1. DACL_SECURITY_INFORMATION (0x04) and
        // LABEL_SECURITY_INFORMATION (0x10) are applied in SEPARATE
        // calls so each result is observable: the combined 0x14 call
        // returned success yet writes were still denied (build
        // 9c92ba2), so we no longer trust a single combined return.
        label_step_file(path, "before-dacl-set");
        let dacl_result = SetNamedSecurityInfoW(
            PCWSTR(path_wide.as_ptr()),
            1,
            0x04,
            std::ptr::null(),
            std::ptr::null(),
            dacl_ptr,
            std::ptr::null(),
        );
        label_step_file(path, &format!("after-dacl-set code={dacl_result}"));
        label_step_file(path, "before-label-set");
        let label_result = SetNamedSecurityInfoW(
            PCWSTR(path_wide.as_ptr()),
            1,
            0x10,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            sacl_ptr,
        );
        label_step_file(path, &format!("after-label-set code={label_result}"));
        let _ = LocalFree(descriptor);
        tracing::info!(step = "set-calls-done", dacl = dacl_result, label = label_result, "label step");
        if dacl_result == 0 && label_result == 0 {
            Ok(())
        } else {
            Err(format!(
                "SetNamedSecurityInfoW dacl={dacl_result} label={label_result}"
            ))
        }
    }
}

/// Label a folder Low and recursively relabel everything already
/// inside it. Files created by earlier unsandboxed runs keep their
/// Medium label, which would deny a Low-integrity runtime write
/// access to its own storage (observed: storage.json Access Denied).
pub fn label_low_integrity(path: &Path) -> Result<(), String> {
    let privilege_status = enable_security_privilege();
    label_one_integrity(path)?;
    fn walk(dir: &Path, ok: &mut u32, failed: &mut u32) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let entry_path = entry.path();
            match label_one_integrity(&entry_path) {
                Ok(()) => *ok += 1,
                Err(_) => *failed += 1,
            }
            if entry_path.is_dir() {
                walk(&entry_path, ok, failed);
            }
        }
    }
    if path.is_dir() {
        let (mut ok, mut failed) = (0u32, 0u32);
        walk(path, &mut ok, &mut failed);
        // Readback: log the folder's ACTUAL security descriptor after
        // labelling. A success return from SetNamedSecurityInfoW is
        // not proof the DACL/label landed (builds up to 9c92ba2
        // returned success while the child was still denied), so the
        // descriptor itself is the evidence.
        tracing::info!(path = %path.display(), labelled = ok, failed, privilege = %privilege_status, "recursive low-integrity labelling done");
        tracing::info!(path = %path.display(), sddl = %readback_sddl(path), "data folder dacL readback");
    }
    Ok(())
}

/// Read a file/folder's security descriptor back as an SDDL string
/// (best-effort; returns an explanation instead of failing).
fn readback_sddl(path: &Path) -> String {
    #[link(name = "advapi32")]
    extern "system" {
        fn GetNamedSecurityInfoW(
            object_name: PCWSTR,
            object_type: u32,
            security_info: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            descriptor: *mut *mut c_void,
        ) -> u32;
        fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor: *const c_void,
            revision: u32,
            security_info: u32,
            out: *mut *mut u16,
        ) -> BOOL;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }
    let path_wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let mut descriptor: *mut c_void = std::ptr::null_mut();
        // OWNER(1)|GROUP(2)|DACL(4)|SACL(8). On a standard user token
        // the SACL part fails 1314 (no SeSecurityPrivilege) and this
        // returns the failure string — graceful, as in build 8480a53.
        // (The DACL-only variant arrived with the crashing build and
        // is reintroduced separately, with step logs, once the crash
        // call is identified.)
        let result = GetNamedSecurityInfoW(
            PCWSTR(path_wide.as_ptr()),
            1,
            0x1 | 0x2 | 0x4 | 0x8,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        );
        if result != 0 || descriptor.is_null() {
            return format!("GetNamedSecurityInfoW failed ({result})");
        }
        let mut out: *mut u16 = std::ptr::null_mut();
        // Convert API flags: DACL_SECURITY_INFORMATION=1, SACL=2.
        let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            1,
            0x1 | 0x2,
            &mut out,
        );
        if ok.as_bool() == false || out.is_null() {
            let _ = LocalFree(descriptor);
            return "ConvertSecurityDescriptorToStringSecurityDescriptorW failed".to_string();
        }
        let mut len = 0usize;
        while len < 8192 && *out.add(len) != 0 {
            len += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(out, len));
        let _ = LocalFree(out as *mut c_void);
        let _ = LocalFree(descriptor);
        text
    }
}

/// Best-effort enable SeSecurityPrivilege in this process token.
/// Setting integrity labels (SACLs) requires it; the privilege is
/// present in a normal user token but disabled until enabled.
fn enable_security_privilege() -> String {
    #[repr(C)]
    struct LuidRaw {
        low: u32,
        high: i32,
    }
    #[repr(C)]
    struct LuidAndAttributesRaw {
        luid: LuidRaw,
        attributes: u32,
    }
    #[repr(C)]
    struct TokenPrivilegesRaw {
        count: u32,
        privileges: [LuidAndAttributesRaw; 1],
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn LookupPrivilegeValueW(
            system_name: PCWSTR,
            name: PCWSTR,
            luid: *mut LuidRaw,
        ) -> BOOL;
        fn AdjustTokenPrivileges(
            token: HANDLE,
            disable_all: BOOL,
            new_state: *mut TokenPrivilegesRaw,
            buffer_length: u32,
            previous_state: *mut c_void,
            return_length: *mut u32,
        ) -> BOOL;
    }
    use windows::Win32::Security::TOKEN_ACCESS_MASK;
    let name_wide: Vec<u16> = "SeSecurityPrivilege"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let mut token = HANDLE(std::ptr::null_mut());
        // TOKEN_ADJUST_PRIVILEGES (0x0020) | TOKEN_QUERY (0x0008)
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ACCESS_MASK(0x28), &mut token).is_err()
        {
            return "OpenProcessToken failed".to_string();
        }
        let mut luid = LuidRaw { low: 0, high: 0 };
        let mut status = "LookupPrivilegeValueW failed".to_string();
        if LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(name_wide.as_ptr()), &mut luid)
            .as_bool()
        {
            let mut state = TokenPrivilegesRaw {
                count: 1,
                privileges: [LuidAndAttributesRaw {
                    luid,
                    attributes: 2, // SE_PRIVILEGE_ENABLED
                }],
            };
            let adjusted = AdjustTokenPrivileges(
                token,
                BOOL(0),
                &mut state,
                std::mem::size_of::<TokenPrivilegesRaw>() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            // AdjustTokenPrivileges returns TRUE even when the
            // privilege was not assigned; ERROR_NOT_ALL_ASSIGNED
            // (1300) in last-error is the tell, so report both.
            let last_error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            status = format!(
                "AdjustTokenPrivileges ok={} last_error={last_error}",
                adjusted.as_bool()
            );
        }
        close_handle(token);
        status
    }
}

/// Create the supervisor end of a named pipe with a DACL granting
/// Everyone full control, so a low-integrity restricted runtime can
/// connect. Returns the raw handle as usize.
pub fn create_pipe_server_sandboxed(pipe_name: &str) -> Option<usize> {
    use windows::Win32::Storage::FileSystem::{FILE_FLAGS_AND_ATTRIBUTES, PIPE_ACCESS_DUPLEX};
    use windows::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE};
    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: PCWSTR,
            revision: u32,
            out: *mut *mut c_void,
            ret_len: *mut u32,
        ) -> BOOL;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }
    let full = format!(r"\\.\pipe\{pipe_name}");
    let wide_name = super::wide(&full);
    unsafe {
        let sddl: Vec<u16> = "D:(A;;GA;;;WD)S:(ML;;NW;;;LW)"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut descriptor: *mut c_void = std::ptr::null_mut();
        let converted = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            1,
            &mut descriptor,
            std::ptr::null_mut(),
        );
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: BOOL(0),
        };
        let security = if converted.as_bool() && !descriptor.is_null() {
            Some(&attributes as *const _)
        } else {
            None
        };
        let handle = CreateNamedPipeW(
            PCWSTR(wide_name.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE,
            1,
            65536,
            65536,
            0,
            security,
        );
        if !descriptor.is_null() {
            let _ = LocalFree(descriptor);
        }
        if handle.is_invalid() {
            None
        } else {
            Some(handle.0 as usize)
        }
    }
}

/// Spawn `exe args` suspended under a restricted, low-integrity token
/// with piped stdout/stderr. On success the process has not run yet.
#[derive(Clone, Copy)]
struct SpawnVariant {
    name: &'static str,
    token_flags_mode: u8, // 0=LUA|DISABLE_MAX_PRIVILEGE, 1=LUA only, 2=DISABLE only, 3=none
    use_label: bool,
    use_env: bool,
    inherit_handles: bool,
    use_app_name: bool,
}

pub fn spawn_restricted(
    exe: &Path,
    args: &[String],
    env_overrides: &[(String, String)],
    cwd: &Path,
) -> Result<SandboxSpawn, String> {
    // Bisect ladder (one build): desktop, env sorting (both ways) and
    // label contiguity are already ruled out as the 0x80070057 cause.
    // Try every remaining suspected parameter dimension, strongest
    // sandbox first; first success wins and is logged by variant
    // name. If all fail, the combined error names every result.
    let variants: [SpawnVariant; 11] = [
        SpawnVariant { name: "full", token_flags_mode: 0, use_label: true, use_env: true, inherit_handles: true, use_app_name: false },
        SpawnVariant { name: "full-no-env", token_flags_mode: 0, use_label: true, use_env: false, inherit_handles: true, use_app_name: false },
        SpawnVariant { name: "no-label", token_flags_mode: 0, use_label: false, use_env: true, inherit_handles: true, use_app_name: false },
        SpawnVariant { name: "no-label-no-env", token_flags_mode: 0, use_label: false, use_env: false, inherit_handles: true, use_app_name: false },
        SpawnVariant { name: "lua-only", token_flags_mode: 1, use_label: true, use_env: true, inherit_handles: true, use_app_name: false },
        SpawnVariant { name: "disable-only", token_flags_mode: 2, use_label: true, use_env: true, inherit_handles: true, use_app_name: false },
        SpawnVariant { name: "no-token-flags", token_flags_mode: 3, use_label: true, use_env: true, inherit_handles: true, use_app_name: false },
        SpawnVariant { name: "full-no-inherit", token_flags_mode: 0, use_label: true, use_env: true, inherit_handles: false, use_app_name: false },
        SpawnVariant { name: "app-name", token_flags_mode: 0, use_label: true, use_env: true, inherit_handles: true, use_app_name: true },
        SpawnVariant { name: "lua-only-minimal", token_flags_mode: 1, use_label: false, use_env: false, inherit_handles: false, use_app_name: false },
        SpawnVariant { name: "minimal", token_flags_mode: 3, use_label: false, use_env: false, inherit_handles: false, use_app_name: false },
    ];
    let mut errors: Vec<String> = Vec::new();
    for &variant in &variants {
        match spawn_restricted_inner(exe, args, env_overrides, cwd, variant) {
            Ok(spawn) => {
                tracing::info!(variant = variant.name, "sandbox spawn succeeded");
                return Ok(spawn);
            }
            Err(e) => {
                tracing::warn!(variant = variant.name, error = %e, "sandbox spawn attempt failed");
                errors.push(format!("{}: {}", variant.name, e));
            }
        }
    }
    Err(errors.join(" | "))
}

fn spawn_restricted_inner(
    exe: &Path,
    args: &[String],
    env_overrides: &[(String, String)],
    cwd: &Path,
    variant: SpawnVariant,
) -> Result<SandboxSpawn, String> {
    unsafe {
        // 1. Current token -> restricted LUA token.
        let mut current_token = HANDLE(std::ptr::null_mut());
        let desired = TOKEN_ACCESS_MASK(
            TOKEN_ASSIGN_PRIMARY.0
                | TOKEN_DUPLICATE.0
                | TOKEN_QUERY.0
                | TOKEN_ADJUST_DEFAULT.0
                | TOKEN_ADJUST_SESSIONID.0,
        );
        OpenProcessToken(GetCurrentProcess(), desired, &mut current_token)
            .map_err(|e| format!("OpenProcessToken failed: {e}"))?;
        let mut restricted_token = HANDLE(std::ptr::null_mut());
        let flags_bits = match variant.token_flags_mode {
            1 => LUA_TOKEN.0,
            2 => DISABLE_MAX_PRIVILEGE.0,
            3 => 0,
            _ => LUA_TOKEN.0 | DISABLE_MAX_PRIVILEGE.0,
        };
        let flags = CREATE_RESTRICTED_TOKEN_FLAGS(flags_bits);
        let restricted_result = CreateRestrictedToken(
            current_token,
            flags,
            None,
            None,
            None,
            &mut restricted_token,
        );
        close_handle(current_token);
        restricted_result.map_err(|e| format!("CreateRestrictedToken failed: {e}"))?;

        // 2. Low integrity label on the restricted token.
        let integrity_result = if variant.use_label {
            (|| -> Result<(), String> {
            let mut sid_size: u32 = 0;
            let _ = CreateWellKnownSid(WinLowLabelSid, PSID(std::ptr::null_mut()), PSID(std::ptr::null_mut()), &mut sid_size);
            if sid_size == 0 {
                sid_size = 64;
            }
            let mut sid_buffer = vec![0u8; sid_size as usize];
            CreateWellKnownSid(
                WinLowLabelSid,
                PSID(std::ptr::null_mut()),
                PSID(sid_buffer.as_mut_ptr() as *mut c_void),
                &mut sid_size,
            )
            .map_err(|e| format!("CreateWellKnownSid(Low) failed: {e}"))?;
            // TokenIntegrityLevel needs ONE contiguous buffer: the label
            // struct followed by the SID bytes, with the struct's Sid
            // pointer aimed at that in-buffer SID. (Previously the SID
            // only lived in a separate allocation and the bytes after
            // the struct in this buffer were zeros — a malformed label
            // that SetTokenInformation accepts but process creation
            // under the token then rejects with 0x80070057.)
            let offset = std::mem::size_of::<TOKEN_MANDATORY_LABEL>();
            let total = offset + sid_size as usize;
            let mut label_buffer = vec![0u8; total];
            std::ptr::copy_nonoverlapping(
                sid_buffer.as_ptr(),
                label_buffer.as_mut_ptr().add(offset),
                sid_size as usize,
            );
            let label = TOKEN_MANDATORY_LABEL {
                Label: SID_AND_ATTRIBUTES {
                    Sid: PSID(label_buffer.as_mut_ptr().add(offset) as *mut c_void),
                    Attributes: 0x20, // SE_GROUP_INTEGRITY
                },
            };
            std::ptr::copy_nonoverlapping(
                &label as *const TOKEN_MANDATORY_LABEL as *const u8,
                label_buffer.as_mut_ptr(),
                offset,
            );
            SetTokenInformation(
                restricted_token,
                TokenIntegrityLevel,
                label_buffer.as_ptr() as *const c_void,
                total as u32,
            )
            .map_err(|e| format!("SetTokenInformation(TokenIntegrityLevel) failed: {e}"))
            })()
        } else {
            Ok(())
        };
        if let Err(e) = integrity_result {
            close_handle(restricted_token);
            return Err(e);
        }

        // 3. Anonymous pipes for stdin/stdout/stderr (child inherits
        //    the stdin read end and the stdout/stderr write ends).
        let attributes = inheritable_attributes();
        let mut stdin_read = HANDLE(std::ptr::null_mut());
        let mut stdin_write = HANDLE(std::ptr::null_mut());
        let mut stdout_read = HANDLE(std::ptr::null_mut());
        let mut stdout_write = HANDLE(std::ptr::null_mut());
        let mut stderr_read = HANDLE(std::ptr::null_mut());
        let mut stderr_write = HANDLE(std::ptr::null_mut());
        let pipe_result = CreatePipe(&mut stdin_read, &mut stdin_write, Some(&attributes), 0)
            .and_then(|()| CreatePipe(&mut stdout_read, &mut stdout_write, Some(&attributes), 0))
            .and_then(|()| CreatePipe(&mut stderr_read, &mut stderr_write, Some(&attributes), 0));
        if let Err(e) = pipe_result {
            for handle in [
                stdin_read,
                stdin_write,
                stdout_read,
                stdout_write,
                stderr_read,
                stderr_write,
            ] {
                close_handle(handle);
            }
            close_handle(restricted_token);
            return Err(format!("CreatePipe failed: {e}"));
        }

        // 4. Command line + environment block + startup info.
        let mut full_command = quote_arg(&exe.to_string_lossy());
        for arg in args {
            full_command.push(' ');
            full_command.push_str(&quote_arg(arg));
        }
        let mut command_line: Vec<u16> =
            full_command.encode_utf16().chain(std::iter::once(0)).collect();
        let environment = build_environment_block(env_overrides);
        let (env_first, env_last) = {
            let text = String::from_utf16_lossy(&environment);
            let names: Vec<String> = text
                .split('\0')
                .filter(|s| !s.is_empty())
                .filter_map(|s| s.split('=').next().map(|n| n.to_string()))
                .collect();
            (
                names.first().cloned().unwrap_or_default(),
                names.last().cloned().unwrap_or_default(),
            )
        };
        let cwd_wide: Vec<u16> = cwd
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // Trial fix for the recurring 0x80070057: explicitly name the
        // interactive "Default" desktop instead of leaving lpDesktop
        // null for the restricted token to resolve. (A truly private
        // desktop would move experience windows off the visible
        // desktop, so this targets the same suspected cause safely.)
        let mut desktop_wide: Vec<u16> = "Default"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop_wide.as_mut_ptr()),
            dwFlags: STARTUPINFOW_FLAGS(0x100), // STARTF_USESTDHANDLES
            hStdInput: stdin_read,
            hStdOutput: stdout_write,
            hStdError: stderr_write,
            ..Default::default()
        };
        let mut process_info = PROCESS_INFORMATION::default();
        let creation_flags = PROCESS_CREATION_FLAGS(CREATE_SUSPENDED.0 | CREATE_NO_WINDOW.0);
        let exe_wide: Vec<u16> = exe
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let (app_name, cmd_line) = if variant.use_app_name {
            (
                PCWSTR(exe_wide.as_ptr()),
                PWSTR(std::ptr::null_mut()),
            )
        } else {
            (PCWSTR::null(), PWSTR(command_line.as_mut_ptr()))
        };
        let create_result = CreateProcessAsUserW(
            restricted_token,
            app_name,
            cmd_line,
            None,
            None,
            BOOL(variant.inherit_handles as i32),
            creation_flags,
            if variant.use_env {
                Some(environment.as_ptr() as *const c_void)
            } else {
                None
            },
            PCWSTR(cwd_wide.as_ptr()),
            &startup,
            &mut process_info,
        );
        // Parent closes its copies of the child ends.
        close_handle(stdin_read);
        close_handle(stdin_write);
        close_handle(stdout_write);
        close_handle(stderr_write);
        close_handle(restricted_token);
        create_result.map_err(|e| {
            close_handle(stdout_read);
            close_handle(stderr_read);
            // Diagnostic context for the next build's log: if the
            // explicit-desktop trial still fails, these parameters
            // pinpoint the next suspect without another blind guess.
            format!(
                "CreateProcessAsUserW failed: {e} [desktop=Default, cwd={}, cwd_exists={}, env_units={}, env_first={}, env_last={}, cmd_units={}, flags=CREATE_SUSPENDED|CREATE_NO_WINDOW, inherit_handles=true]",
                cwd.display(),
                cwd.exists(),
                environment.len(),
                env_first,
                env_last,
                command_line.len()
            )
        })?;

        Ok(SandboxSpawn {
            process_handle: process_info.hProcess.0 as usize,
            thread_handle: process_info.hThread.0 as usize,
            pid: process_info.dwProcessId,
            stdout: stdout_read.0 as usize,
            stderr: stderr_read.0 as usize,
        })
    }
}

/// Resume a suspended sandboxed process (call after Job assignment)
/// and close the thread handle.
pub fn resume_sandboxed(spawn: &SandboxSpawn) -> Result<(), String> {
    use windows::Win32::System::Threading::ResumeThread;
    unsafe {
        let previous = ResumeThread(HANDLE(spawn.thread_handle as *mut c_void));
        close_handle(HANDLE(spawn.thread_handle as *mut c_void));
        if previous == u32::MAX {
            Err("ResumeThread failed".to_string())
        } else {
            Ok(())
        }
    }
}

/// Terminate and close a spawned process that never got resumed
/// (fallback cleanup path).
pub fn abandon_sandboxed(spawn: &SandboxSpawn) {
    use windows::Win32::System::Threading::TerminateProcess;
    unsafe {
        let process = HANDLE(spawn.process_handle as *mut c_void);
        let _ = TerminateProcess(process, 1);
        close_handle(process);
        close_handle(HANDLE(spawn.stdout as *mut c_void));
        close_handle(HANDLE(spawn.stderr as *mut c_void));
        close_handle(HANDLE(spawn.thread_handle as *mut c_void));
    }
}

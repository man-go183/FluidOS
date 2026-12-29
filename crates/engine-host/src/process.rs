// Split from main.rs — shared crate items are imported via `use super::*`.
use super::*;

/// Assign a spawned runtime process to a Windows Job Object with hard
/// resource limits (1 active process, 1 GiB process memory, kill-on-job-
/// close). The job handle is intentionally leaked: closing it would kill
/// the child, and the OS reclaims it when the supervisor exits.
/// Returns false when any step failed (callers log it — a child running
/// without kernel limits must never be silent).
pub(crate) fn assign_job_limits(process_raw: *mut std::ffi::c_void, cpu_rate: u32) -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, SetInformationJobObject,
            JobObjectCpuRateControlInformation, JobObjectExtendedLimitInformation,
            JOBOBJECT_CPU_RATE_CONTROL_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_CPU_RATE_CONTROL_ENABLE, JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
            JOB_OBJECT_LIMIT, JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_CPU_RATE_CONTROL,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
        };
        use windows_core::PCWSTR;
        let job = match CreateJobObjectW(None, PCWSTR::null()) {
            Ok(job) => job,
            Err(_) => return false,
        };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        let cpu_flag = if cpu_rate > 0 {
            JOB_OBJECT_LIMIT_CPU_RATE_CONTROL
        } else {
            JOB_OBJECT_LIMIT(0)
        };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_PROCESS_MEMORY
            | cpu_flag;
        limits.BasicLimitInformation.ActiveProcessLimit = 1;
        limits.ProcessMemoryLimit = 1_073_741_824; // 1 GiB
        let mut ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok.is_ok() && cpu_rate > 0 {
            // Kernel hard cap: CpuRate is percent-of-total-cpu x 100.
            let mut rate_info = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION::default();
            rate_info.ControlFlags =
                JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP;
            rate_info.Anonymous.CpuRate = cpu_rate;
            ok = SetInformationJobObject(
                job,
                JobObjectCpuRateControlInformation,
                &rate_info as *const JOBOBJECT_CPU_RATE_CONTROL_INFORMATION
                    as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
            );
        }
        if ok.is_ok() {
            AssignProcessToJobObject(job, HANDLE(process_raw)).is_ok()
        } else {
            let _ = CloseHandle(job);
            false
        }
    }
    #[cfg(not(windows))]
    {
        let _ = cpu_rate;
        let _ = process_raw;
        false
    }
}


// ---------------------------------------------------------------------------
// Named-pipe helpers (windows crate, verified signatures)
// ---------------------------------------------------------------------------

pub(crate) fn pipe_write(handle: windows::Win32::Foundation::HANDLE, bytes: &[u8]) -> bool {
    use windows::Win32::Storage::FileSystem::WriteFile;
    unsafe {
        let mut written: u32 = 0;
        WriteFile(handle, Some(bytes), Some(&mut written), None).is_ok()
    }
}

pub(crate) fn pipe_read_chunk(
    handle: windows::Win32::Foundation::HANDLE,
    buffer: &mut [u8],
) -> Option<usize> {
    use windows::Win32::Storage::FileSystem::ReadFile;
    unsafe {
        let mut read: u32 = 0;
        match ReadFile(handle, Some(buffer), Some(&mut read), None) {
            Ok(()) if read > 0 => Some(read as usize),
            _ => None,
        }
    }
}

/// Create the supervisor end of a named pipe. Returns raw handle as usize.
pub(crate) fn create_pipe_server(pipe_name: &str) -> Option<usize> {
    use windows::Win32::Storage::FileSystem::{FILE_FLAGS_AND_ATTRIBUTES, PIPE_ACCESS_DUPLEX};
    use windows::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE};
    let full = format!(r"\\.\pipe\{pipe_name}");
    let wide_name = wide(&full);
    unsafe {
        let handle = CreateNamedPipeW(
            windows_core::PCWSTR(wide_name.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE,
            1,
            65536,
            65536,
            0,
            None,
        );
        if handle.is_invalid() {
            None
        } else {
            Some(handle.0 as usize)
        }
    }
}

pub(crate) fn close_handle_usize(handle: usize) {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    if handle != 0 {
        unsafe {
            let _ = CloseHandle(HANDLE(handle as *mut core::ffi::c_void));
        }
    }
}

/// Stream lines from a raw pipe HANDLE (sandboxed child output) into
/// the supervisor log channel. The reader thread owns the handle.
pub(crate) fn spawn_line_reader(handle: usize, name: &str, tx: Sender<ChildEvent>) {
    let line_name = name.to_string();
    std::thread::spawn(move || {
        use windows::Win32::Foundation::HANDLE;
        let handle = HANDLE(handle as *mut core::ffi::c_void);
        let mut buffer = [0u8; 4096];
        let mut leftover = String::new();
        loop {
            let Some(read) = pipe_read_chunk(handle, &mut buffer) else {
                break;
            };
            leftover.push_str(&String::from_utf8_lossy(&buffer[..read]));
            while let Some(pos) = leftover.find('\n') {
                let line: String = leftover.drain(..=pos).collect();
                let _ = tx.send(ChildEvent::Log(
                    line_name.clone(),
                    line.trim_end_matches(['\n', '\r']).to_string(),
                ));
            }
        }
        close_handle_usize(handle.0 as usize);
    });
}

/// Sample one running process: CPU percent (of one core, smoothed over
/// the sample interval) + working-set/private-commit bytes.
pub(crate) fn sample_process_profile(running: &mut Running) {
    use windows::Win32::Foundation::{HANDLE, FILETIME};
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_ACCESS_RIGHTS,
    };
    unsafe {
        let Ok(process) = OpenProcess(
            PROCESS_ACCESS_RIGHTS(0x0400 | 0x0010), // QUERY_INFORMATION | VM_READ
            windows::Win32::Foundation::BOOL(0),
            running.proc.pid,
        ) else {
            return;
        };
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user).is_ok() {
            let to_100ns = |t: &FILETIME| -> u128 {
                ((t.dwHighDateTime as u128) << 32) | t.dwLowDateTime as u128
            };
            let cpu_100ns = to_100ns(&kernel) + to_100ns(&user);
            let now = Instant::now();
            if let Some((prev_cpu, prev_at)) = running.cpu_prev {
                let wall_ns = now.duration_since(prev_at).as_nanos();
                if wall_ns > 0 {
                    let delta = cpu_100ns.saturating_sub(prev_cpu) as f64;
                    running.cpu_percent = delta * 100.0 / wall_ns as f64;
                }
            }
            running.cpu_prev = Some((cpu_100ns, now));
        }
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(
            process,
            &mut counters,
            counters.cb,
        )
        .is_ok()
        {
            running.mem_working_bytes = counters.WorkingSetSize as u64;
            running.mem_private_bytes = counters.PagefileUsage as u64;
        }
        let _ = windows::Win32::Foundation::CloseHandle(process);
    }
    running.last_profile = Instant::now();
}

pub(crate) const AUTOSTART_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Register `<exe> --autostart` under HKCU Run (visible Settings
/// toggle only — never invisible).
pub(crate) fn set_autostart(exe: &Path) -> std::result::Result<(), String> {
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE,
        REG_OPEN_CREATE_OPTIONS, REG_VALUE_TYPE,
    };
    let sub_wide = wide(AUTOSTART_SUBKEY);
    let value = format!("\"{}\" --autostart", exe.to_string_lossy());
    let value_wide = wide(&value);
    let mut bytes = Vec::with_capacity(value_wide.len() * 2);
    for unit in &value_wide {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    unsafe {
        let mut key = HKEY(std::ptr::null_mut());
        let ret = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            windows_core::PCWSTR(sub_wide.as_ptr()),
            0,
            windows_core::PCWSTR::null(),
            REG_OPEN_CREATE_OPTIONS(0),
            KEY_WRITE,
            None,
            &mut key,
            None,
        );
        if ret.0 != 0 {
            return Err(format!("cannot open Run key (error {})", ret.0));
        }
        let ret = RegSetValueExW(
            key,
            windows_core::PCWSTR(wide("FluidOS").as_ptr()),
            0,
            REG_VALUE_TYPE(1), // REG_SZ
            Some(&bytes),
        );
        let _ = RegCloseKey(key);
        if ret.0 != 0 {
            return Err(format!("cannot write autostart value (error {})", ret.0));
        }
        Ok(())
    }
}

/// Remove the FluidOS autostart value (missing value is fine).
pub(crate) fn clear_autostart() -> std::result::Result<(), String> {
    use windows::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE,
    };
    let sub_wide = wide(AUTOSTART_SUBKEY);
    let name_wide = wide("FluidOS");
    unsafe {
        let mut key = HKEY(std::ptr::null_mut());
        let ret = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            windows_core::PCWSTR(sub_wide.as_ptr()),
            0,
            KEY_WRITE,
            &mut key,
        );
        if ret.0 != 0 {
            return Ok(()); // key missing: autostart already off
        }
        let ret = RegDeleteValueW(key, windows_core::PCWSTR(name_wide.as_ptr()));
        let _ = RegCloseKey(key);
        if ret.0 != 0 && ret.0 != 2 {
            return Err(format!("cannot remove autostart value (error {})", ret.0));
        }
        Ok(())
    }
}

/// Connect as the runtime end of the pipe, retrying briefly while the
/// supervisor sets the server up.
pub(crate) fn connect_pipe_client(pipe_name: &str) -> Option<usize> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_CREATION_DISPOSITION, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE,
        OPEN_EXISTING,
    };
    let _ = FILE_CREATION_DISPOSITION::default();
    let full = format!(r"\\.\pipe\{pipe_name}");
    let wide_name = wide(&full);
    for _ in 0..50 {
        unsafe {
            let result = CreateFileW(
                windows_core::PCWSTR(wide_name.as_ptr()),
                0x8000_0000 | 0x4000_0000, // GENERIC_READ | GENERIC_WRITE
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                HANDLE(std::ptr::null_mut()),
            );
            if let Ok(handle) = result {
                return Some(handle.0 as usize);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

// ---------------------------------------------------------------------------
// Supervisor
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct ExpEntry {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
}

/// A spawned runtime process, in either spawn flavour: a normal
/// `std::process::Child`, or a sandboxed raw process handle (created
/// suspended via CreateProcessAsUser, owned here).
pub(crate) struct ProcHandle {
    pub(crate) child: Option<Child>,
    /// Owned process HANDLE for the raw (sandboxed) flavour; 0 for Child.
    pub(crate) raw_handle: usize,
    pub(crate) pid: u32,
}

impl ProcHandle {
    pub(crate) fn from_child(child: Child) -> Self {
        let pid = child.id();
        Self { child: Some(child), raw_handle: 0, pid }
    }

    pub(crate) fn from_raw(handle: usize, pid: u32) -> Self {
        Self { child: None, raw_handle: handle, pid }
    }

    /// Some(exit_code) once exited (code -1 when unknown), None while running.
    pub(crate) fn try_wait(&mut self) -> Option<i32> {
        if let Some(child) = self.child.as_mut() {
            return match child.try_wait() {
                Ok(Some(status)) => Some(status.code().unwrap_or(-1)),
                _ => None,
            };
        }
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::Threading::GetExitCodeProcess;
        const STILL_ACTIVE: u32 = 259;
        let mut code: u32 = 0;
        let result = unsafe {
            GetExitCodeProcess(HANDLE(self.raw_handle as *mut core::ffi::c_void), &mut code)
        };
        match result {
            Ok(()) if code != STILL_ACTIVE => Some(code as i32),
            _ => None,
        }
    }

    pub(crate) fn kill(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::Threading::TerminateProcess;
        unsafe {
            let _ = TerminateProcess(HANDLE(self.raw_handle as *mut core::ffi::c_void), 1);
        }
        // Brief bounded wait so the process is really gone before the
        // supervisor forgets it (pipe EOF reaches the runtime reader).
        for _ in 0..40 {
            if self.try_wait().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Close the owned raw handle (Child flavour closes via Drop).
    pub(crate) fn close(&self) {
        if self.raw_handle != 0 {
            close_handle_usize(self.raw_handle);
        }
    }
}

pub(crate) struct Running {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) proc: ProcHandle,
    pub(crate) pipe_handle: usize,
    pub(crate) last_pong: Instant,
    pub(crate) warned_stale: bool,
    /// Profiling (launcher panel + logs only, never on windows).
    pub(crate) sandboxed: bool,
    pub(crate) cpu_percent: f64,
    pub(crate) mem_working_bytes: u64,
    pub(crate) mem_private_bytes: u64,
    pub(crate) cpu_prev: Option<(u128, Instant)>,
    pub(crate) frame_ms: f64,
    pub(crate) fps: f64,
    pub(crate) js_last_ms: f64,
    pub(crate) js_max_ms: f64,
    pub(crate) last_profile: Instant,
    /// Disk-quota sweep state (30 s cadence, warn-once per breach).
    pub(crate) last_disk_check: Instant,
    pub(crate) disk_warned: bool,
    /// Runtime reported it is staying alive headless (last window
    /// closed, lifecycle callback voted stay).
    pub(crate) headless: bool,
}

pub(crate) enum ChildEvent {
    Pong(String),
    Log(String, String),
    /// name, frame_ms, fps, js_last_ms, js_max_ms (from runtime STATS).
    Stats(String, f64, f64, f64, f64),
    /// Runtime is staying alive headless after its last window closed.
    Headless(String),
    /// Runtime HELLO authenticated on the up-pipe (mailbox drain point).
    Hello(String),
    /// Inter-experience envelope (instance name, raw JSON after "IX ").
    InterExp(String, String),
}


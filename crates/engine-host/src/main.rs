#![windows_subsystem = "windows"]
//! FluidOS binary — Build 3 modes:
//! - **Supervisor (default):** owns the launcher window, scans the
//!   Experiences folder, spawns one runtime process per running experience,
//!   supervises them over named pipes (heartbeat + logs), and hosts the
//!   built-in editor (separate thread/window).
//! - **Runtime (`--runtime <path> --pipe <name>`):** one experience per
//!   process. Connects to the supervisor pipe, runs the experience via
//!   engine-script, and pumps its windows. If the supervisor dies, the
//!   pipe breaks and the runtime exits (no orphan experiences).
//! - **Legacy direct (`<path>` / `--experience <path>`):** Build 2 style
//!   in-process run with the host invite window (dev convenience).
//!
//! Experiences draw their own windows and decide their own behaviour
//! (including what Esc means — the engine never force-closes on Esc).

mod diagnostics;
mod ix;
mod sandbox;
mod webedit;

use engine_core::settings::{
    load_startup_names, resolve_language, save_startup_names, toggle_startup_name, ui_string,
};
use engine_core::{AppSettings, CoreError, CoreResult, EngineConfig};
use engine_win::{
    Color, DrawCommand, UiEvent, UiEventKind, WindowId, WindowOptions, APP_MESSAGE,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

slint::include_modules!();

// show/hide/window/as_weak/global are ComponentHandle trait methods
// (docs.rs slint trait.ComponentHandle) — the trait must be in scope at
// every call site (tray helpers, sync fn, run_slint_launcher).
use slint::ComponentHandle;

/// `APP_MESSAGE` (WM_USER+2137) is owned by engine-win and imported above,
/// so the editor's PostMessageW and engine-win's dispatch arm can't drift.
const APP_CODE_EDITOR_RUN: u32 = 1;
const APP_CODE_EDITOR_CLOSED: u32 = 2;
const APP_CODE_THEME: u32 = 3;

static PENDING_EDITOR_RUN: Mutex<Option<PathBuf>> = Mutex::new(None);
static PENDING_THEME: Mutex<Option<String>> = Mutex::new(None);
static PENDING_EDITOR_CLOSED: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Supervisor -> running editors theme push: (sequence, mode). The
/// editor timer polls this and applies newer sequences live, so a
/// launcher chip change reaches already-open editors.
static LAUNCHER_THEME_PUSH: Mutex<(u64, String)> = Mutex::new((0, String::new()));

fn push_theme_to_editors(mode: &str) {
    if let Ok(mut slot) = LAUNCHER_THEME_PUSH.lock() {
        slot.0 += 1;
        slot.1 = mode.to_string();
    }
}

/// Slint is the default launcher. `FLUIDOS_UI=canvas` keeps the legacy
/// canvas launcher available as an opt-out.
fn slint_ui_requested() -> bool {
    std::env::var("FLUIDOS_UI")
        .map(|v| !v.trim().eq_ignore_ascii_case("canvas"))
        .unwrap_or(true)
}

fn main() {
    // WinRT apartment for Windows.UI.Composition (shaped acrylic). The
    // supervisor and every runtime child enter through here.
    // Slint/winit initializes its own STA apartment (OleInitialize) on
    // this thread; RoInitialize(MTA) first makes that fail with
    // RPC_E_CHANGED_MODE. The Slint path needs no WinRT here (theme
    // detection is a registry read), so skip the MTA init in that mode.
    #[cfg(windows)]
    if !slint_ui_requested() {
        unsafe {
            let _ = windows::Win32::System::WinRT::RoInitialize(
                windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
            );
        }
    }
    match run() {
        Err(error) => {
            eprintln!("fluidos failed: {error}");
            std::process::exit(1);
        }
        // Normal returns hard-exit: returning through lang_start
        // cleanup was observed to stall for seconds (process stuck
        // in exit limbo after window close) on the runtime path.
        Ok(()) => exit_process_zero(),
    }
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Data root from config: absolute `data_dir` as-is, relative to the exe dir.
/// Single root for supervisor.log, per-experience logs/permissions/storage,
/// and recents.json.
fn resolve_data_root(config: &EngineConfig) -> PathBuf {
    if config.data_dir.is_absolute() {
        config.data_dir.clone()
    } else {
        exe_dir().join(&config.data_dir)
    }
}

/// Rotate a log file at 1 MiB: `<name>.log` -> `<name>.log.1` (replacing
/// any previous `.1`). Called before appends in the supervisor.
fn rotate_log_if_large(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > 1_000_000 {
            let rotated = path.with_extension("log.1");
            let _ = std::fs::rename(path, rotated);
        }
    }
}

/// Per-launch IPC token: the runtime must present it in its HELLO line
/// before the supervisor accepts its heartbeats.
fn make_ipc_token(counter: u64) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos
        ^ ((std::process::id() as u64) << 32)
        ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!("{mixed:016x}")
}

/// Read a native EDIT control's text (0 hwnd -> empty).
fn read_edit_text(hwnd_usize: usize) -> String {
    if hwnd_usize == 0 {
        return String::new();
    }
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowTextLengthW, GetWindowTextW};
    unsafe {
        let hwnd = HWND(hwnd_usize as *mut core::ffi::c_void);
        let len = GetWindowTextLengthW(hwnd).max(0) as usize;
        if len == 0 {
            return String::new();
        }
        let mut buffer = vec![0u16; len + 1];
        let copied = GetWindowTextW(hwnd, &mut buffer);
        String::from_utf16_lossy(&buffer[..(copied.max(0) as usize).min(buffer.len())])
    }
}

/// Assign a spawned runtime process to a Windows Job Object with hard
/// resource limits (1 active process, 1 GiB process memory, kill-on-job-
/// close). The job handle is intentionally leaked: closing it would kill
/// the child, and the OS reclaims it when the supervisor exits.
/// Returns false when any step failed (callers log it — a child running
/// without kernel limits must never be silent).
fn assign_job_limits(process_raw: *mut std::ffi::c_void, cpu_rate: u32) -> bool {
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

/// Add the supervisor's tray icon (created once). Callback messages arrive
/// on `hwnd` as TRAY_CALLBACK_MSG (engine-win TrayCallback in canvas mode,
/// slint_drop_wndproc in Slint mode). Returns false if the icon could not be
/// added so callers can log the failure.
fn add_tray_icon(hwnd: windows::Win32::Foundation::HWND) -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::Shell::{
            Shell_NotifyIconW, NIF_GUID, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
            NIM_SETVERSION, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
        };
        use windows::Win32::Foundation::HINSTANCE;
        use windows::Win32::UI::WindowsAndMessaging::{LoadIconW, HICON, IDI_APPLICATION};
        // Custom app icon (resource 1, embedded from assets/fluidos.ico);
        // fall back to the generic application icon if it cannot load.
        let icon = GetModuleHandleW(windows_core::PCWSTR::null())
            .ok()
            .and_then(|m| {
                LoadIconW(HINSTANCE(m.0), windows_core::PCWSTR(1usize as *const u16))
                    .or_else(|_| LoadIconW(HINSTANCE::default(), IDI_APPLICATION))
                    .ok()
            });
        let Some(icon) = icon else {
            tracing::warn!("tray icon: failed to load application icon");
            return false;
        };
        let mut data: NOTIFYICONDATAW = core::mem::zeroed();
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = TRAY_ICON_ID;
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_GUID;
        data.guidItem = windows_core::GUID::from_u128(0x7f3a9c41_2b8d_4e15_9c6a_2d5e8f1a3b77);
        data.uCallbackMessage = TRAY_CALLBACK_MSG;
        data.hIcon = HICON(icon.0);
        let tip: Vec<u16> = "FluidOS".encode_utf16().chain(std::iter::once(0)).collect();
        for (i, unit) in tip.iter().enumerate() {
            if i < data.szTip.len() {
                data.szTip[i] = *unit;
            }
        }
        let mut added = Shell_NotifyIconW(NIM_ADD, &data).as_bool();
        if !added {
            // Clear a ghost icon left by a crashed earlier run, then retry.
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            added = Shell_NotifyIconW(NIM_ADD, &data).as_bool();
        }
        if added {
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &data);
        }
        if !added {
            tracing::warn!("tray icon: Shell_NotifyIconW(NIM_ADD) failed");
        }
        added
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        true
    }
}

fn remove_tray_icon(hwnd: windows::Win32::Foundation::HWND) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::Shell::{Shell_NotifyIconW, NIM_DELETE, NOTIFYICONDATAW};
        let mut data: NOTIFYICONDATAW = core::mem::zeroed();
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = TRAY_ICON_ID;
        data.uFlags = windows::Win32::UI::Shell::NIF_GUID;
        data.guidItem = windows_core::GUID::from_u128(0x7f3a9c41_2b8d_4e15_9c6a_2d5e8f1a3b77);
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
    }
    #[cfg(not(windows))]
    let _ = hwnd;
}

const TRAY_MENU_OPEN: u32 = 1001;
const TRAY_MENU_EXIT: u32 = 1002;

/// Show the tray context menu (Open FluidOS / Exit) at the cursor and
/// return the chosen command id (0 = dismissed/Esc). Standard Win32
/// sequence: foreground the owner window first so the menu dismisses
/// correctly, then post WM_NULL afterwards to release the foreground.
fn show_tray_menu(hwnd: windows::Win32::Foundation::HWND, launcher_visible: bool) -> u32 {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::{LPARAM, POINT, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, PostMessageW,
            SetForegroundWindow, TrackPopupMenuEx, MF_SEPARATOR, MF_STRING, TPM_RETURNCMD,
            TPM_RIGHTBUTTON, WM_NULL,
        };
        use windows_core::PCWSTR;
        let Ok(menu) = CreatePopupMenu() else {
            return 0;
        };
        let open_title = wide("Open FluidOS");
        let exit_title = wide("Exit FluidOS");
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            TRAY_MENU_OPEN as usize,
            PCWSTR(open_title.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            TRAY_MENU_EXIT as usize,
            PCWSTR(exit_title.as_ptr()),
        );
        let mut point = POINT::default();
        let _ = GetCursorPos(&mut point);
        let foregrounded = SetForegroundWindow(hwnd);
        // DIAGNOSTIC (temporary): tray right-click reportedly hangs.
        // These fields separate the suspects: foreground failure on a
        // hidden owner, hang inside TrackPopupMenuEx (no return log),
        // or a hang after the menu returns (choice logged, action not).
        tracing::debug!(visible = launcher_visible, foreground_ok = foregrounded.as_bool(), x = point.x, y = point.y, "tray menu: showing");
        // The windows 0.58 wrapper takes raw u32 flags and returns BOOL;
        // with TPM_RETURNCMD the chosen command id comes back in .0.
        let flags = TPM_RETURNCMD.0 | TPM_RIGHTBUTTON.0;
        let choice = TrackPopupMenuEx(menu, flags, point.x, point.y, hwnd, None).0 as u32;
        let last_error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        tracing::info!(choice, last_error, "tray menu: returned");
        let _ = DestroyMenu(menu);
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        choice
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        0
    }
}

fn sanitize_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "experience".to_string()
    } else {
        cleaned
    }
}

fn experience_name(path: &Path) -> String {
    if path.is_dir() {
        if let Some(name) = manifest_name(path) {
            return name;
        }
        path.file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "experience".to_string())
    } else {
        path.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "experience".to_string())
    }
}

fn manifest_name(folder: &Path) -> Option<String> {
    let text = std::fs::read_to_string(folder.join("experience.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get("name")?.as_str().map(str::to_string)
}

/// Resolve an experience path (folder or single file) to its entry
/// script (manifest main/entry/script for folders, default main.js).
fn entry_script_path(path: &Path) -> PathBuf {
    if path.is_dir() {
        let mut entry_name = "main.js".to_string();
        if let Ok(text) = std::fs::read_to_string(path.join("experience.json")) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                for key in ["main", "entry", "script"] {
                    if let Some(e) = value.get(key).and_then(|v| v.as_str()) {
                        entry_name = e.to_string();
                        break;
                    }
                }
            }
        }
        path.join(entry_name)
    } else {
        path.to_path_buf()
    }
}

/// Static scan: does the entry script call Engine.setAlive (the
/// headless declaration)?
fn entry_script_declares_headless(path: &Path) -> bool {
    std::fs::read_to_string(entry_script_path(path))
        .map(|src| src.contains("Engine.setAlive"))
        .unwrap_or(false)
}

/// True if `needle` occurs in `src` not immediately followed by an
/// identifier character (so "system.screen" doesn't match
/// "system.screenshot", "Engine.fetch" doesn't match "Engine.fetchX").
fn text_contains_call(src: &str, needle: &str) -> bool {
    src.match_indices(needle).any(|(i, _)| {
        match src.as_bytes().get(i + needle.len()) {
            None => true,
            Some(&b) => !(b.is_ascii_alphanumeric() || b == b'_' || b == b'$'),
        }
    })
}

/// Static scan of an entry script for requested gated APIs. Returns
/// capability keys whose APIs appear in the source. Display filter
/// only — runtime gating stays the enforcement, and the panel's
/// show-all fallback covers dynamically-dispatched calls the scan
/// cannot see. Cached by (path, mtime) in the Supervisor.
fn scan_requested_capabilities(script_path: &Path) -> Vec<String> {
    let Ok(src) = std::fs::read_to_string(script_path) else {
        return Vec::new();
    };
    let mut caps: Vec<&'static str> = Vec::new();
    let mut add = |cap: &'static str| {
        if !caps.contains(&cap) {
            caps.push(cap);
        }
    };
    for (needle, cap) in [
        ("Engine.fetch", "network"),
        ("Engine.fetchStream", "network"),
        ("Engine.download", "network"),
        ("Engine.webSocket", "network"),
        ("Engine.setAlive", "headless"),
        ("Engine.send", "messaging"),
        ("Engine.broadcast", "messaging"),
        ("Engine.request", "messaging"),
        ("Engine.onMessage", "messaging"),
        ("Engine.onRequest", "messaging"),
        ("Engine.listExperiences", "messaging"),
        ("registerHotKey", "hotkeys"),
        ("unregisterHotKey", "hotkeys"),
    ] {
        if text_contains_call(&src, needle) {
            add(cap);
        }
    }
    const SYSTEM_METHODS: &[(&str, &str)] = &[
        ("battery", "battery"),
        ("volume", "volume"),
        ("setVolume", "volume"),
        ("volumeUp", "volume"),
        ("volumeDown", "volume"),
        ("mute", "volume"),
        ("outputDevices", "volume"),
        ("inputDevices", "volume"),
        ("defaultOutput", "volume"),
        ("mediaPlayPause", "media"),
        ("mediaNext", "media"),
        ("mediaPrevious", "media"),
        ("mediaStop", "media"),
        ("playAudio", "media"),
        ("stopAudio", "media"),
        ("mediaSession", "media"),
        ("clipboardGet", "clipboard"),
        ("clipboardSet", "clipboard"),
        ("clipboardFormats", "clipboard"),
        ("clipboardFiles", "clipboard"),
        ("cpu", "stats"),
        ("memory", "stats"),
        ("disk", "stats"),
        ("uptimeSeconds", "stats"),
        ("cpuCount", "stats"),
        ("osVersion", "stats"),
        ("computerName", "stats"),
        ("userName", "stats"),
        ("env", "stats"),
        ("isElevated", "stats"),
        ("drives", "stats"),
        ("gpu", "stats"),
        ("notify", "notify"),
        ("toast", "notify"),
        ("screenshot", "screenshot"),
        ("screenshotRegion", "screenshot"),
        ("openUrl", "shell"),
        ("openPath", "shell"),
        ("network", "network"),
        ("displays", "display"),
        ("screen", "display"),
        ("listWindows", "windows"),
        ("focusWindow", "windows"),
        ("closeAppWindow", "windows"),
        ("processes", "processes"),
        ("killProcess", "processes"),
        ("readFile", "files"),
        ("writeFile", "files"),
        ("fileExists", "files"),
        ("listFiles", "files"),
        ("watchFolder", "files"),
        ("registryRead", "registry"),
        ("registryWriteString", "registry"),
        ("wifi", "wifi"),
        ("wifiConnect", "wifi"),
        ("brightness", "brightness"),
        ("setBrightness", "brightness"),
        ("printers", "devices"),
        ("bluetoothDevices", "devices"),
    ];
    for (method, cap) in SYSTEM_METHODS {
        if text_contains_call(&src, &format!("system.{method}")) {
            add(cap);
        }
    }
    caps.iter().map(|c| c.to_string()).collect()
}

// ---------------------------------------------------------------------------
// Named-pipe helpers (windows crate, verified signatures)
// ---------------------------------------------------------------------------

fn pipe_write(handle: windows::Win32::Foundation::HANDLE, bytes: &[u8]) -> bool {
    use windows::Win32::Storage::FileSystem::WriteFile;
    unsafe {
        let mut written: u32 = 0;
        WriteFile(handle, Some(bytes), Some(&mut written), None).is_ok()
    }
}

fn pipe_read_chunk(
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
fn create_pipe_server(pipe_name: &str) -> Option<usize> {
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

fn close_handle_usize(handle: usize) {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    if handle != 0 {
        unsafe {
            let _ = CloseHandle(HANDLE(handle as *mut core::ffi::c_void));
        }
    }
}

/// Stream lines from a raw pipe HANDLE (sandboxed child output) into
/// the supervisor log channel. The reader thread owns the handle.
fn spawn_line_reader(handle: usize, name: &str, tx: Sender<ChildEvent>) {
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
fn sample_process_profile(running: &mut Running) {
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

const AUTOSTART_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Register `<exe> --autostart` under HKCU Run (visible Settings
/// toggle only — never invisible).
fn set_autostart(exe: &Path) -> std::result::Result<(), String> {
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
fn clear_autostart() -> std::result::Result<(), String> {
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
fn connect_pipe_client(pipe_name: &str) -> Option<usize> {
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
struct ExpEntry {
    name: String,
    path: PathBuf,
}

/// A spawned runtime process, in either spawn flavour: a normal
/// `std::process::Child`, or a sandboxed raw process handle (created
/// suspended via CreateProcessAsUser, owned here).
struct ProcHandle {
    child: Option<Child>,
    /// Owned process HANDLE for the raw (sandboxed) flavour; 0 for Child.
    raw_handle: usize,
    pid: u32,
}

impl ProcHandle {
    fn from_child(child: Child) -> Self {
        let pid = child.id();
        Self { child: Some(child), raw_handle: 0, pid }
    }

    fn from_raw(handle: usize, pid: u32) -> Self {
        Self { child: None, raw_handle: handle, pid }
    }

    /// Some(exit_code) once exited (code -1 when unknown), None while running.
    fn try_wait(&mut self) -> Option<i32> {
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

    fn kill(&mut self) {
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
    fn close(&self) {
        if self.raw_handle != 0 {
            close_handle_usize(self.raw_handle);
        }
    }
}

struct Running {
    name: String,
    path: PathBuf,
    proc: ProcHandle,
    pipe_handle: usize,
    last_pong: Instant,
    warned_stale: bool,
    /// Profiling (launcher panel + logs only, never on windows).
    sandboxed: bool,
    cpu_percent: f64,
    mem_working_bytes: u64,
    mem_private_bytes: u64,
    cpu_prev: Option<(u128, Instant)>,
    frame_ms: f64,
    fps: f64,
    js_last_ms: f64,
    js_max_ms: f64,
    last_profile: Instant,
    /// Disk-quota sweep state (30 s cadence, warn-once per breach).
    last_disk_check: Instant,
    disk_warned: bool,
    /// Runtime reported it is staying alive headless (last window
    /// closed, lifecycle callback voted stay).
    headless: bool,
}

enum ChildEvent {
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

#[derive(Debug, Clone)]
struct Hit {
    entry: usize,
    action: HitAction,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum HitAction {
    ToggleRun,
    Edit,
    /// Index into CAPABILITIES.
    Permission(usize),
    /// Per-experience sandbox on/off (stored as "sandbox"/"sandbox-off"
    /// entries in permissions.json; absent = Settings default).
    ToggleSandbox,
    /// Per-experience write opt-in ("write" entry; default off). Only
    /// gates writes while the sandbox is OFF.
    ToggleWrite,
    Refresh,
    NewExp,
    DeleteExp,
    ScrollUp,
    ScrollDown,
    PanelScrollUp,
    PanelScrollDown,
    SettingsScrollUp,
    SettingsScrollDown,
    PasteRun,
    SaveAsPaste,
    /// Per-experience "Launch at startup" mark toggle.
    ToggleStartup,
    /// Permissions panel filter: show all capability chips (vs only the
    /// ones the selected entry's code requests, per the static scan).
    ToggleShowAllCaps,
    OpenSettings,
    CloseSettings,
    ToggleAutostart,
    CycleLanguage,
    CycleRender,
    CycleSandbox,
    CycleEditor,
    CycleTheme,
    CycleFetchCap,
    CycleDownloadCap,
    CycleStreamCap,
    CycleCpuCap,
    CycleDiskCap,
    ToggleFailClosed,
    CycleExpFetchCap,
    CycleExpDownloadCap,
    CycleExpStreamCap,
    CycleExpCpuCap,
    CycleExpDiskCap,
    SaveSettings,
    ExportDiagnostics,
    ExportLogTail,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ViewMode {
    Launcher,
    Settings,
}

struct Supervisor {
    experiences_dir: PathBuf,
    exe_dir: PathBuf,
    data_root: PathBuf,
    entries: Vec<ExpEntry>,
    running: Vec<Running>,
    tx: Sender<ChildEvent>,
    rx: Receiver<ChildEvent>,
    selected: Option<usize>,
    launcher: Option<WindowId>,
    launcher_visible: bool,
    tray_added: bool,
    search_hwnd: usize,
    paste_hwnd: usize,
    query: String,
    scroll: usize,
    panel_scroll: usize,
    panel_scroll_entry: usize,
    settings_scroll: usize,
    delete_armed: Option<String>,
    hits: Vec<Hit>,
    status: String,
    dirty: bool,
    /// A theme change happened this event: apply the caption theme
    /// only AFTER the body redraw below, so header and body flip in
    /// the same presented frame instead of caption-first.
    theme_dirty: bool,
    counter: u64,
    open_editors: Vec<PathBuf>,
    settings: AppSettings,
    settings_path: PathBuf,
    view: ViewMode,
    /// Native EDIT in the Settings view (data-folder field).
    settings_edit_hwnd: usize,
    settings_edit_shown: bool,
    paste_edit_shown: bool,
    /// Slint path: pasted-script text supplied by the UI (paste_hwnd stays 0 there).
    paste_override: String,
    /// Experiences marked "Launch at startup" (explicit; default none).
    startup_names: Vec<String>,
    /// Permissions panel: false = show only scan-requested chips,
    /// true = show all (fallback for dynamically-dispatched APIs).
    show_all_caps: bool,
    /// Static-scan cache for the selected entry script.
    scan_cache_path: PathBuf,
    scan_cache_mtime: Option<std::time::SystemTime>,
    scan_cache_caps: Vec<String>,
    /// In-flight inter-experience requests by supervisor id.
    ix_pending: std::collections::HashMap<u64, ix::IxPending>,
    /// Supervisor-side inter-experience request id counter.
    ix_seq: u64,
}

thread_local! {
    static SUPERVISOR: RefCell<Option<Supervisor>> = const { RefCell::new(None) };
}

/// Launcher palette, resolved from the editor theme setting
/// (system = follow Windows). The launcher follows the same mode
/// as the editor, so flipping the Editor theme chip recolors
/// the launcher live.
#[derive(Debug, Clone, Copy)]
struct CanvasPalette {
    bg: Color,
    panel: Color,
    panel_sel: Color,
    orange: Color,
    text: Color,
    muted: Color,
    dark_text: Color,
    teal: Color,
    slate: Color,
}

fn launcher_palette(dark: bool) -> CanvasPalette {
    if dark {
        CanvasPalette {
            bg: Color::new(15, 23, 34, 255),
            panel: Color::new(30, 41, 59, 255),
            panel_sel: Color::new(44, 58, 82, 255),
            orange: Color::new(249, 115, 22, 255),
            text: Color::new(226, 232, 240, 255),
            muted: Color::new(148, 163, 184, 255),
            dark_text: Color::new(15, 23, 34, 255),
            teal: Color::new(20, 184, 166, 255),
            slate: Color::new(51, 65, 85, 255),
        }
    } else {
        CanvasPalette {
            bg: Color::new(248, 250, 252, 255),
            panel: Color::new(255, 255, 255, 255),
            panel_sel: Color::new(226, 232, 240, 255),
            orange: Color::new(249, 115, 22, 255),
            text: Color::new(15, 23, 34, 255),
            muted: Color::new(100, 116, 139, 255),
            dark_text: Color::new(255, 255, 255, 255),
            teal: Color::new(13, 148, 136, 255),
            slate: Color::new(203, 213, 225, 255),
        }
    }
}

const ROW_Y0: f32 = 118.0;
const ROW_H: f32 = 58.0;

/// The engine capabilities, in launcher-toggle order. Names must match
/// engine-script's require_permission capability strings. The toggles
/// (data/<experience>/permissions.json) are the single permission store:
/// a capability runs only while its toggle is on for that experience.
const CAPABILITIES: [(&str, &str); 20] = [
    ("battery", "Battery"),
    ("volume", "Volume"),
    ("media", "Media keys"),
    ("clipboard", "Clipboard"),
    ("stats", "CPU/RAM/disk"),
    ("notify", "Notifications"),
    ("screenshot", "Screenshot"),
    ("shell", "Open links"),
    ("network", "Network"),
    ("display", "Display"),
    ("windows", "Windows"),
    ("processes", "Processes"),
    ("files", "Files"),
    ("registry", "Registry"),
    ("hotkeys", "Hotkeys"),
    ("brightness", "Brightness"),
    ("wifi", "Wi-Fi"),
    ("devices", "Devices"),
    ("headless", "Headless"),
    ("messaging", "Messaging"),
];

/// Size-cap ladders (MiB) for the network limits: global Settings
/// ceilings and per-experience operative caps share the ladders.
const FETCH_MB_LADDER: [u64; 4] = [1, 5, 10, 25];
const DOWNLOAD_MB_LADDER: [u64; 5] = [100, 500, 1024, 5120, 20480];
/// CPU quota ladder in hundredths of a core (50 = 0.5 core ... 400 =
/// 4 cores, the hard ceiling). Preset cycle only — no free numbers.
const CPU_X100_LADDER: [u64; 4] = [50, 100, 200, 400];
/// Per-experience data-folder disk quota ladder (MiB); 1024 is the
/// hard ceiling.
const DISK_MB_LADDER: [u64; 3] = [64, 256, 1024];

fn next_ladder(cur: u64, ladder: &[u64]) -> u64 {
    ladder.iter().copied().find(|v| *v > cur).unwrap_or(ladder[0])
}

fn fmt_mb(mb: u64) -> String {
    if mb >= 1024 && mb % 1024 == 0 {
        format!("{} GB", mb / 1024)
    } else {
        format!("{mb} MB")
    }
}

fn fmt_cores(x100: u64) -> String {
    match x100 {
        50 => "0.5 core".to_string(),
        100 => "1 core".to_string(),
        _ => format!("{} cores", x100 / 100),
    }
}

/// Logical processor count for CPU-rate conversion (Job CPU rate is
/// a percentage of TOTAL cpu; presets are expressed in cores).
fn logical_cores() -> u64 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u64)
        .unwrap_or(1)
        .max(1)
}

/// Effective CPU quota (hundredths of a core) for an experience:
/// per-experience preset clamped by the global ceiling; the result
/// never exceeds the preset ladder maximum or the machine size.
fn effective_cpu_x100(per_exp: Option<u64>, ceiling_x100: u64) -> u64 {
    let v = per_exp.unwrap_or(200).min(ceiling_x100.max(50)).max(50);
    v.min(CPU_X100_LADDER[CPU_X100_LADDER.len() - 1])
}

/// Effective disk quota (MiB) for an experience: per-experience
/// preset clamped by the global ceiling (1 GiB max).
fn effective_disk_mb(per_exp: Option<u64>, ceiling_mb: u64) -> u64 {
    per_exp
        .unwrap_or(256)
        .min(ceiling_mb.max(64))
        .clamp(64, DISK_MB_LADDER[DISK_MB_LADDER.len() - 1])
}

/// Recursive byte size of a directory tree (0 when missing).
fn dir_size_bytes(root: &Path) -> u64 {
    fn walk(p: &Path, total: &mut u64) {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                walk(&path, total);
            } else if let Ok(m) = e.metadata() {
                *total = total.saturating_add(m.len());
            }
        }
    }
    let mut total: u64 = 0;
    walk(root, &mut total);
    total
}

/// Recursively copy a dropped experience folder into Experiences/<name>/.
/// A top-level `data` directory is skipped: runtime data always lives in
/// <exe>/data/<experience>/, never inside the experience folder.
fn copy_dir_all(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in std::fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        if name == "data" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        if from.is_dir() {
            copy_dir_all(&from, &to)?;
        } else {
            std::fs::copy(&from, &to).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn downloads_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.is_empty() {
            return PathBuf::from(profile).join("Downloads");
        }
    }
    exe_dir().join("Downloads")
}

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, entry) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
        *entry = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

fn collect_dir_files(root: &Path, arc_root: &str, out: &mut Vec<(String, PathBuf)>) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else { continue };
        let mut items: Vec<_> = read.flatten().collect();
        items.sort_by_key(|e| e.file_name());
        for entry in items {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                if let Ok(rel) = path.strip_prefix(root) {
                    let arc = format!("{arc_root}/{}", rel.to_string_lossy().replace('\\', "/"));
                    out.push((arc, path));
                }
            }
        }
    }
}

/// Everything belonging to one experience: its folder (or single file)
/// plus its runtime data under <data_root>/<name>/, mapped to "<name>/data/".
fn collect_exp_files(data_root: &Path, entry: &ExpEntry, out: &mut Vec<(String, PathBuf)>) {
    let prefix = sanitize_name(&entry.name);
    if entry.path.is_dir() {
        collect_dir_files(&entry.path, &prefix, out);
    } else if entry.path.is_file() {
        if let Some(file_name) = entry.path.file_name() {
            out.push((
                format!("{prefix}/{}", file_name.to_string_lossy()),
                entry.path.clone(),
            ));
        }
    }
    let data_dir = data_root.join(&prefix);
    if data_dir.is_dir() {
        collect_dir_files(&data_dir, &format!("{prefix}/data"), out);
    }
}

/// Minimal ZIP writer (stored, no compression): local headers, central
/// directory, end record. UTF-8 flag set; entry names use '/' separators.
fn write_stored_zip(path: &Path, files: &[(String, PathBuf)]) -> Result<(), String> {
    if files.len() > u16::MAX as usize {
        return Err("too many files to zip".to_string());
    }
    // Fixed DOS timestamp (2026-12-26) keeps exports byte-stable.
    let dos_time: u16 = 0;
    let dos_date: u16 = ((2026u16 - 1980) << 9) | (12 << 5) | 26;
    let mut buf: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (arc, src) in files {
        let data = std::fs::read(src).map_err(|e| format!("{}: {e}", src.display()))?;
        if data.len() > u32::MAX as usize || arc.len() > u16::MAX as usize {
            return Err(format!("{}: too large to zip", src.display()));
        }
        let crc = crc32(&data);
        let name = arc.as_bytes();
        let size = data.len() as u32;
        let offset = buf.len() as u32;
        buf.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
        buf.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
        buf.extend_from_slice(&0u16.to_le_bytes()); // stored
        buf.extend_from_slice(&dos_time.to_le_bytes());
        buf.extend_from_slice(&dos_date.to_le_bytes());
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(name);
        buf.extend_from_slice(&data);
        central.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0x0800u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&dos_time.to_le_bytes());
        central.extend_from_slice(&dos_date.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }
    let cd_start = buf.len() as u32;
    let cd_size = central.len() as u32;
    buf.extend_from_slice(&central);
    buf.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&(files.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(files.len() as u16).to_le_bytes());
    buf.extend_from_slice(&cd_size.to_le_bytes());
    buf.extend_from_slice(&cd_start.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    std::fs::write(path, &buf).map_err(|e| format!("{}: {e}", path.display()))
}

fn scan_entries(dir: &Path) -> Vec<ExpEntry> {
    let mut out: Vec<ExpEntry> = Vec::new();
    if let Ok(read) = std::fs::read_dir(dir) {
        for entry in read.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.join("experience.json").exists() || path.join("main.js").exists() {
                    out.push(ExpEntry { name: experience_name(&path), path });
                }
            } else {
                let is_js = path
                    .extension()
                    .map(|e| e == "js" || e == "mjs")
                    .unwrap_or(false);
                if is_js {
                    out.push(ExpEntry { name: experience_name(&path), path });
                }
            }
        }
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

/// Effective sandbox mode for an experience: an explicit
/// "sandbox-off"/"sandbox" toggle entry wins; absent both, the
/// app-wide Settings default applies.
fn effective_sandboxed(toggles: &[String], settings_default_restricted: bool) -> bool {
    if toggles.iter().any(|g| g == "sandbox-off") {
        false
    } else if toggles.iter().any(|g| g == "sandbox") {
        true
    } else {
        settings_default_restricted
    }
}

/// Confirmation for turning the sandbox OFF (full-access launch).
#[cfg(windows)]
fn confirm_sandbox_off() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDOK, MB_ICONWARNING, MB_OKCANCEL,
    };
    unsafe {
        MessageBoxW(
            windows::Win32::Foundation::HWND(std::ptr::null_mut()),
            windows_core::w!("Turn OFF the sandbox for this experience?\n\nIt will run with FULL access to your Windows account, like any app you run yourself.\nFile and registry writes stay blocked until you enable the Write toggle."),
            windows_core::w!("FluidOS - sandbox off"),
            MB_OKCANCEL | MB_ICONWARNING,
        ) == IDOK
    }
}

#[cfg(not(windows))]
fn confirm_sandbox_off() -> bool {
    true
}

impl Supervisor {
    fn running_by_name(&self, name: &str) -> Option<usize> {
        self.running.iter().position(|r| r.name == name)
    }

    fn permissions_path(&self, entry_name: &str) -> PathBuf {
        self.data_root
            .join(sanitize_name(entry_name))
            .join("permissions.json")
    }

    /// Read permissions.json in either format: legacy array of
    /// grant strings, or object {"grants":[...],"limits":{...}}.
    fn load_permissions_file(
        &self,
        entry_name: &str,
    ) -> (Vec<String>, (Option<u64>, Option<u64>, Option<u64>, Option<u64>, Option<u64>)) {
        let text = match std::fs::read_to_string(self.permissions_path(entry_name)) {
            Ok(t) => t,
            Err(_) => return (Vec::new(), (None, None, None, None, None)),
        };
        let v: serde_json::Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => return (Vec::new(), (None, None, None, None, None)),
        };
        let grants = match &v {
            serde_json::Value::Array(a) => a
                .iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect(),
            serde_json::Value::Object(_) => v
                .get("grants")
                .and_then(|g| g.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let lim = |k: &str| v.get("limits").and_then(|l| l.get(k)).and_then(|n| n.as_u64());
        (
            grants,
            (
                lim("fetch_mb"),
                lim("download_mb"),
                lim("stream_mb"),
                lim("cpu_x100"),
                lim("disk_mb"),
            ),
        )
    }

    fn load_toggles(&self, entry_name: &str) -> Vec<String> {
        self.load_permissions_file(entry_name).0
    }

    /// Explicit denies in permissions.json (object form "denies" array).
    /// Used by the headless toggle: declared-but-denied must differ from
    /// never-touched (which defaults on when the entry declares it).
    fn load_denies(&self, entry_name: &str) -> Vec<String> {
        let text = match std::fs::read_to_string(self.permissions_path(entry_name)) {
            Ok(t) => t,
            Err(_) => return Vec::new(),
        };
        let v: serde_json::Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        v.get("denies")
            .and_then(|d| d.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn load_limits(
        &self,
        entry_name: &str,
    ) -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
        self.load_permissions_file(entry_name).1
    }

    fn write_permissions_file(
        &self,
        entry_name: &str,
        toggles: &[String],
        limits: (Option<u64>, Option<u64>, Option<u64>, Option<u64>, Option<u64>),
        denies: &[String],
    ) -> Option<()> {
        let path = self.permissions_path(entry_name);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let no_limits = limits.0.is_none()
            && limits.1.is_none()
            && limits.2.is_none()
            && limits.3.is_none()
            && limits.4.is_none();
        let text = if no_limits && denies.is_empty() {
            serde_json::to_string(toggles).ok()?
        } else {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "grants".to_string(),
                serde_json::Value::from(toggles.to_vec()),
            );
            if !no_limits {
                let mut lim = serde_json::Map::new();
                if let Some(v) = limits.0 {
                    lim.insert("fetch_mb".to_string(), serde_json::Value::from(v));
                }
                if let Some(v) = limits.1 {
                    lim.insert("download_mb".to_string(), serde_json::Value::from(v));
                }
                if let Some(v) = limits.2 {
                    lim.insert("stream_mb".to_string(), serde_json::Value::from(v));
                }
                if let Some(v) = limits.3 {
                    lim.insert("cpu_x100".to_string(), serde_json::Value::from(v));
                }
                if let Some(v) = limits.4 {
                    lim.insert("disk_mb".to_string(), serde_json::Value::from(v));
                }
                obj.insert("limits".to_string(), serde_json::Value::Object(lim));
            }
            if !denies.is_empty() {
                obj.insert(
                    "denies".to_string(),
                    serde_json::Value::from(denies.to_vec()),
                );
            }
            serde_json::to_string(&serde_json::Value::Object(obj)).ok()?
        };
        std::fs::write(&path, text).ok()
    }

    fn save_toggles(&self, entry_name: &str, toggles: &[String]) -> Option<()> {
        let limits = self.load_limits(entry_name);
        let denies = self.load_denies(entry_name);
        self.write_permissions_file(entry_name, toggles, limits, &denies)
    }

    fn save_limits(
        &self,
        entry_name: &str,
        limits: (Option<u64>, Option<u64>, Option<u64>, Option<u64>, Option<u64>),
    ) -> Option<()> {
        let toggles = self.load_toggles(entry_name);
        let denies = self.load_denies(entry_name);
        self.write_permissions_file(entry_name, &toggles, limits, &denies)
    }

    /// Capabilities the selected entry's code statically requests
    /// (scan-filter for the permissions panel), cached by (path, mtime)
    /// so editor saves are picked up without rescanning every frame.
    fn requested_capabilities(&mut self, entry: &ExpEntry) -> Vec<String> {
        let script = entry_script_path(&entry.path);
        let mtime = std::fs::metadata(&script)
            .and_then(|m| m.modified())
            .ok();
        if self.scan_cache_path == script && self.scan_cache_mtime == mtime {
            return self.scan_cache_caps.clone();
        }
        let caps = scan_requested_capabilities(&script);
        self.scan_cache_path = script;
        self.scan_cache_mtime = mtime;
        self.scan_cache_caps = caps.clone();
        caps
    }

    /// Effective headless state for the launcher chip: explicit deny
    /// wins, then explicit grant, else the scan default (entry script
    /// contains an Engine.setAlive call). Mirrors the runtime rule.
    fn headless_effective_host(&self, entry: &ExpEntry) -> bool {
        if self
            .load_denies(&entry.name)
            .iter()
            .any(|d| d == "headless")
        {
            return false;
        }
        if self
            .load_toggles(&entry.name)
            .iter()
            .any(|g| g == "headless")
        {
            return true;
        }
        entry_script_declares_headless(&entry.path)
    }

    fn save_headless_toggle(&self, entry_name: &str, on: bool) -> Option<()> {
        let mut grants = self.load_toggles(entry_name);
        let mut denies = self.load_denies(entry_name);
        if on {
            if !grants.iter().any(|g| g == "headless") {
                grants.push("headless".to_string());
            }
            denies.retain(|d| d != "headless");
        } else {
            grants.retain(|g| g != "headless");
            if !denies.iter().any(|d| d == "headless") {
                denies.push("headless".to_string());
            }
        }
        let limits = self.load_limits(entry_name);
        self.write_permissions_file(entry_name, &grants, limits, &denies)
    }

    fn cycle_exp_limit(&mut self, entry: usize, kind: u8) {
        let Some(entry_data) = self.entries.get(entry).cloned() else {
            return;
        };
        let (mut f, mut d, mut s, mut c, mut k) = self.load_limits(&entry_data.name);
        let (label, value_text, ceiling_text) = match kind {
            0 => {
                let v = next_ladder(f.unwrap_or(10), &FETCH_MB_LADDER);
                f = Some(v);
                ("Fetch mem", fmt_mb(v), fmt_mb(self.settings.fetch_mb))
            }
            1 => {
                let v = next_ladder(d.unwrap_or(1024), &DOWNLOAD_MB_LADDER);
                d = Some(v);
                ("Download", fmt_mb(v), fmt_mb(self.settings.download_mb))
            }
            2 => {
                let v = next_ladder(s.unwrap_or(1024), &DOWNLOAD_MB_LADDER);
                s = Some(v);
                ("Stream total", fmt_mb(v), fmt_mb(self.settings.stream_mb))
            }
            3 => {
                let v = next_ladder(c.unwrap_or(200), &CPU_X100_LADDER)
                    .min(self.settings.cpu_limit.max(50));
                c = Some(v);
                ("CPU", fmt_cores(v), fmt_cores(self.settings.cpu_limit))
            }
            _ => {
                let v = next_ladder(k.unwrap_or(256), &DISK_MB_LADDER)
                    .min(self.settings.disk_limit_mb.max(64));
                k = Some(v);
                ("Disk data", fmt_mb(v), fmt_mb(self.settings.disk_limit_mb))
            }
        };
        match self.save_limits(&entry_data.name, (f, d, s, c, k)) {
            Some(()) => {
                self.status = format!(
                    "{} limit {} for {} (global ceiling {})",
                    label,
                    value_text,
                    entry_data.name,
                    ceiling_text,
                )
            }
            None => {
                self.status = format!("could not save size limit for {}", entry_data.name)
            }
        }
        self.dirty = true;
    }

    fn toggle_permission(&mut self, entry: usize, cap_index: usize) {
        let Some(entry_data) = self.entries.get(entry).cloned() else {
            return;
        };
        let Some((capability, label)) = CAPABILITIES.get(cap_index).copied() else {
            return;
        };
        if capability == "headless" {
            let now_on = !self.headless_effective_host(&entry_data);
            let saved = self.save_headless_toggle(&entry_data.name, now_on);
            self.status = match saved {
                Some(()) => format!(
                    "{label} {} for {}",
                    if now_on { "on" } else { "off" },
                    entry_data.name
                ),
                None => format!("could not save permission toggle for {}", entry_data.name),
            };
            self.dirty = true;
            return;
        }
        let mut toggles = self.load_toggles(&entry_data.name);
        let now_on = if toggles.iter().any(|g| g == capability) {
            toggles.retain(|g| g != capability);
            false
        } else {
            toggles.push(capability.to_string());
            true
        };
        let saved = self.save_toggles(&entry_data.name, &toggles);
        self.status = match saved {
            Some(()) => format!(
                "{label} {} for {}",
                if now_on { "on" } else { "off" },
                entry_data.name
            ),
            None => format!("could not save permission toggle for {}", entry_data.name),
        };
        self.dirty = true;
    }

    /// Flip the "write" pseudo-toggle. Only consulted while the
    /// sandbox is OFF (see engine-script require_write_allowed);
    /// sandboxed writes are confined by the sandbox itself.
    fn toggle_write(&mut self, entry: usize) {
        let Some(entry_data) = self.entries.get(entry).cloned() else {
            return;
        };
        let mut toggles = self.load_toggles(&entry_data.name);
        let now_on = if toggles.iter().any(|g| g == "write") {
            toggles.retain(|g| g != "write");
            false
        } else {
            toggles.push("write".to_string());
            true
        };
        let saved = self.save_toggles(&entry_data.name, &toggles);
        self.status = match saved {
            Some(()) => format!(
                "Write {} for {} (file/registry writes while sandbox is off)",
                if now_on { "on" } else { "off" },
                entry_data.name
            ),
            None => format!("could not save Write toggle for {}", entry_data.name),
        };
        self.dirty = true;
    }

    /// Flip the per-experience sandbox mode. Turning OFF asks for
    /// explicit confirmation; the change applies on next launch
    /// (the token is chosen at spawn time).
    fn toggle_sandbox(&mut self, entry: usize) {
        let Some(entry_data) = self.entries.get(entry).cloned() else {
            return;
        };
        let mut toggles = self.load_toggles(&entry_data.name);
        let now_sandboxed =
            effective_sandboxed(&toggles, self.settings.wants_restricted_sandbox());
        if now_sandboxed {
            if !confirm_sandbox_off() {
                self.status = "sandbox unchanged".to_string();
                self.dirty = true;
                return;
            }
            toggles.retain(|g| g != "sandbox");
            // Every ON->OFF transition resets Write to off: writes at
            // full integrity need a fresh opt-in each time the sandbox
            // is turned off (not per launch — once enabled while the
            // sandbox stays off, "write" persists across runs).
            toggles.retain(|g| g != "write");
            if !toggles.iter().any(|g| g == "sandbox-off") {
                toggles.push("sandbox-off".to_string());
            }
            let saved = self.save_toggles(&entry_data.name, &toggles);
            self.status = match saved {
                Some(()) => format!(
                    "Sandbox OFF for {} (full access on next launch; writes blocked until Write is on)",
                    entry_data.name
                ),
                None => format!("could not save sandbox toggle for {}", entry_data.name),
            };
        } else {
            toggles.retain(|g| g != "sandbox-off");
            if !toggles.iter().any(|g| g == "sandbox") {
                toggles.push("sandbox".to_string());
            }
            let saved = self.save_toggles(&entry_data.name, &toggles);
            self.status = match saved {
                Some(()) => format!("Sandbox ON for {}", entry_data.name),
                None => format!("could not save sandbox toggle for {}", entry_data.name),
            };
        }
        self.dirty = true;
    }

    fn append_log(&self, name: &str, line: &str) {
        let dir = self.data_root.join(sanitize_name(name));
        if std::fs::create_dir_all(&dir).is_ok() {
            use std::io::Write;
            let log_path = dir.join("supervisor.log");
            rotate_log_if_large(&log_path);
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
            {
                let _ = writeln!(file, "{line}");
            }
        }
    }

    fn recents_path(&self) -> PathBuf {
        self.data_root.join("recents.json")
    }

    fn load_recents(&self) -> Vec<String> {
        std::fs::read_to_string(self.recents_path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn record_recent(&self, name: &str) {
        let mut recents = self.load_recents();
        recents.retain(|entry| entry != name);
        recents.insert(0, name.to_string());
        recents.truncate(16);
        let path = self.recents_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string(&recents) {
            let _ = std::fs::write(&path, text);
        }
    }

    /// Display order: filtered by the search query, recent experiences
    /// first (in recents order), then the rest in scan (alphabetical) order.
    fn display_indices(&self) -> Vec<usize> {
        let query = self.query.trim().to_lowercase();
        let mut indices: Vec<usize> = (0..self.entries.len())
            .filter(|&i| {
                query.is_empty() || self.entries[i].name.to_lowercase().contains(&query)
            })
            .collect();
        let recents = self.load_recents();
        if !recents.is_empty() {
            indices.sort_by_key(|&i| {
                recents
                    .iter()
                    .position(|entry| *entry == self.entries[i].name)
                    .unwrap_or(usize::MAX)
            });
        }
        indices
    }

    fn ensure_selected_visible(&mut self) {
        let Some(selected) = self.selected else { return };
        let display = self.display_indices();
        if let Some(position) = display.iter().position(|&i| i == selected) {
            if position < self.scroll {
                self.scroll = position;
            } else if position >= self.scroll + 4 {
                self.scroll = position - 3;
            }
        }
    }

    /// Install a dropped path into Experiences/ and launch the installed
    /// copy. This is the end-user install flow: dropping a folder or a
    /// single .js on the launcher makes it a permanent, listed experience
    /// (with launcher toggles and a working editor). Manual placement in
    /// Experiences/ keeps working too — such paths launch in place.
    fn install_and_launch(&mut self, path: PathBuf) {
        match self.install(&path) {
            Ok(installed) => {
                self.entries = scan_entries(&self.experiences_dir);
                let name = experience_name(&installed);
                if let Some(index) = self.entries.iter().position(|e| e.name == name) {
                    self.selected = Some(index);
                }
                self.status = format!("installed {name}");
                self.launch(installed);
            }
            Err(e) => {
                self.status = format!("install failed: {e}");
            }
        }
        self.dirty = true;
    }

    fn install(&self, path: &Path) -> Result<PathBuf, String> {
        // Already a top-level entry inside Experiences/? Launch in place.
        let canon_exp = std::fs::canonicalize(&self.experiences_dir)
            .unwrap_or_else(|_| self.experiences_dir.clone());
        let canon_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if canon_path.parent() == Some(canon_exp.as_path()) {
            return Ok(path.to_path_buf());
        }
        let name = sanitize_name(&experience_name(path));
        if path.is_dir() {
            let dest = self.experiences_dir.join(&name);
            copy_dir_all(path, &dest)?;
            Ok(dest)
        } else {
            // Single file: install as Experiences/<stem>/main.js so the
            // folder entry rule applies and the editor can list/edit it.
            let dest_dir = self.experiences_dir.join(&name);
            std::fs::create_dir_all(&dest_dir).map_err(|e| e.to_string())?;
            let dest = dest_dir.join("main.js");
            std::fs::copy(path, &dest).map_err(|e| e.to_string())?;
            Ok(dest_dir)
        }
    }

    fn launch(&mut self, path: PathBuf) {
        let name = experience_name(&path);
        if self.running_by_name(&name).is_some() {
            self.status = format!("{name} is already running");
            self.dirty = true;
            return;
        }
        self.counter += 1;
        let token = make_ipc_token(self.counter);
        // Pipe name embeds the per-launch token: names are not
        // guessable/enumerable from pid+counter alone (pipe DACL
        // for sandboxed runtimes is necessarily broad).
        let pipe_name = format!("FluidOS-{}-{}-{}", std::process::id(), self.counter, token);
        // Two pipes, one per direction: concurrent synchronous ops on a
        // single pipe endpoint serialize (a write blocks behind a
        // pending read), so heartbeat (up) and STOP commands (down)
        // never share an endpoint in either process.
        let down_pipe_name = format!("{pipe_name}-down");
        let exp_toggles = self.load_toggles(&name);
        let exp_limits = self.load_limits(&name);
        let cpu_x100 = effective_cpu_x100(exp_limits.3, self.settings.cpu_limit);
        // Job CPU rate: percent-of-total x 100 (5000 = 50%).
        let cpu_rate = ((cpu_x100 * 100) / logical_cores()).min(10_000) as u32;
        let want_sandbox = effective_sandboxed(&exp_toggles, self.settings.wants_restricted_sandbox())
            && !matches!(std::env::var("FLUIDOS_SANDBOX").as_deref(), Ok("job"));
        if !want_sandbox {
            self.append_log(
                &name,
                "sandbox: OFF for this experience (full-user token; Job limits still applied; writes gated by the Write toggle)",
            );
        }
        let make_server = |n: &str| -> Option<usize> {
            if want_sandbox {
                sandbox::create_pipe_server_sandboxed(n)
            } else {
                create_pipe_server(n)
            }
        };
        let Some(server_handle) = make_server(&pipe_name) else {
            self.status = format!("could not start {name}: pipe creation failed");
            self.dirty = true;
            return;
        };
        let Some(down_handle) = make_server(&down_pipe_name) else {
            close_handle_usize(server_handle);
            self.status = format!("could not start {name}: pipe creation failed");
            self.dirty = true;
            return;
        };
        // Accept the child's down-pipe connection whenever it arrives
        // (blocks in this helper thread until the child connects).
        {
            let down = down_handle;
            std::thread::spawn(move || {
                use windows::Win32::Foundation::HANDLE;
                use windows::Win32::System::Pipes::ConnectNamedPipe;
                let handle = HANDLE(down as *mut core::ffi::c_void);
                unsafe {
                    let _ = ConnectNamedPipe(handle, None);
                }
            });
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("fluidos.exe"));
        let runtime_args: Vec<String> = vec![
            "--runtime".to_string(),
            path.to_string_lossy().into_owned(),
            "--pipe".to_string(),
            pipe_name.clone(),
            "--token".to_string(),
            token.clone(),
        ];
        let render_backend = if self.settings.wants_dcomp() { "dcomp" } else { "hwnd" };
        let mut proc_handle: Option<ProcHandle> = None;
        let mut sandboxed = false;
        if want_sandbox {
            let exp_dir = self.data_root.join(sanitize_name(&name));
            let _ = std::fs::create_dir_all(&exp_dir);
            if let Err(e) = sandbox::label_low_integrity(&exp_dir) {
                tracing::warn!(error = %e, experience = %name, "sandbox label failed");
                self.append_log(
                    &name,
                    &format!("sandbox: could not label data folder low-integrity ({e}); storage writes may fail inside the sandbox"),
                );
            }
            // Also label the experience SOURCE folder Low (option A,
            // decided from rest-test results): the files API and
            // screenshots write next to main.js, and a Low child
            // cannot write to a Medium folder even though it can
            // read it. Same treatment/grants as the data folder.
            let src_dir = if path.is_dir() {
                path.to_path_buf()
            } else {
                path.parent().map(|p| p.to_path_buf()).unwrap_or_default()
            };
            if !src_dir.as_os_str().is_empty() {
                if let Err(e) = sandbox::label_low_integrity(&src_dir) {
                    tracing::warn!(error = %e, experience = %name, "sandbox label failed (source folder)");
                    self.append_log(
                        &name,
                        &format!("sandbox: could not label experience folder low-integrity ({e}); file writes may fail inside the sandbox"),
                    );
                }
            }
            // Also set them on our own environment: the working
            // sandbox variant passes no explicit env block, so the
            // child inherits ours and must still see the overrides.
            std::env::set_var("FLUIDOS_DATA_DIR", &self.data_root);
            std::env::set_var("FLUIDOS_RENDER_BACKEND", &render_backend);
            std::env::set_var("FLUIDOS_SANDBOX", "1");
            let env_overrides = vec![
                (
                    "FLUIDOS_DATA_DIR".to_string(),
                    self.data_root.to_string_lossy().into_owned(),
                ),
                (
                    "FLUIDOS_RENDER_BACKEND".to_string(),
                    render_backend.to_string(),
                ),
                ("FLUIDOS_SANDBOX".to_string(), "1".to_string()),
            ];
            match sandbox::spawn_restricted(&exe, &runtime_args, &env_overrides, &exp_dir) {
                Ok(spawn) => {
                    // Job first, resume second: no unfenced window.
                    if !assign_job_limits(spawn.process_handle as *mut core::ffi::c_void, cpu_rate) {
                        self.append_log(&name, "sandbox: Job assignment failed; aborting sandboxed start");
                        sandbox::abandon_sandboxed(&spawn);
                    } else {
                        match sandbox::resume_sandboxed(&spawn) {
                            Ok(()) => {
                                spawn_line_reader(spawn.stdout, &name, self.tx.clone());
                                spawn_line_reader(spawn.stderr, &name, self.tx.clone());
                                proc_handle =
                                    Some(ProcHandle::from_raw(spawn.process_handle, spawn.pid));
                                sandboxed = true;
                            }
                            Err(e) => {
                                self.append_log(&name, &format!("sandbox: resume failed ({e}); aborting sandboxed start"));
                                sandbox::abandon_sandboxed(&spawn);
                            }
                        }
                    }
                }
                Err(e) => {
                    self.append_log(
                        &name,
                        &format!("sandbox spawn failed ({e}); falling back to Job-only spawn"),
                    );
                }
            }
        }
        if proc_handle.is_none() && want_sandbox && self.settings.sandbox_fail_closed {
            self.append_log(
                &name,
                "sandbox: FAIL-CLOSED (Settings) — refusing to launch unsandboxed after sandbox spawn failure",
            );
            self.status =
                format!("could not start {name}: sandbox spawn failed and fail-closed is ON");
            self.dirty = true;
            close_handle_usize(server_handle);
            close_handle_usize(down_handle);
            return;
        }
        if proc_handle.is_none() {
            let mut command = Command::new(&exe);
            command
                .args(&runtime_args)
                .env("FLUIDOS_DATA_DIR", &self.data_root)
                .env("FLUIDOS_RENDER_BACKEND", render_backend)
                .env("FLUIDOS_SANDBOX", "0")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(e) => {
                    self.status = format!("could not start {name}: {e}");
                    self.dirty = true;
                    close_handle_usize(server_handle);
                    close_handle_usize(down_handle);
                    return;
                }
            };
            // Resource limits (job object) before any output handling.
            {
                use std::os::windows::io::AsRawHandle;
                if !assign_job_limits(child.as_raw_handle() as *mut core::ffi::c_void, cpu_rate) {
                    self.append_log(
                        &name,
                        "warning: Job assignment failed — process runs without kernel resource limits",
                    );
                }
            }
            // Stream stdout/stderr lines into the supervisor log channel.
            if let Some(stdout) = child.stdout.take() {
                let tx = self.tx.clone();
                let line_name = name.clone();
                std::thread::spawn(move || {
                    let reader = BufReader::new(stdout);
                    for line in reader.lines().flatten() {
                        let _ = tx.send(ChildEvent::Log(line_name.clone(), line));
                    }
                });
            }
            if let Some(stderr) = child.stderr.take() {
                let tx = self.tx.clone();
                let line_name = name.clone();
                std::thread::spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().flatten() {
                        let _ = tx.send(ChildEvent::Log(line_name.clone(), line));
                    }
                });
            }
            proc_handle = Some(ProcHandle::from_child(child));
        }
        let proc_handle = proc_handle.expect("spawn produced a process handle");
        self.record_recent(&name);
        // Pipe reader: heartbeat PONGs from the runtime (up-pipe,
        // read-only in this process; STOP goes through the down-pipe).
        if server_handle != 0 {
            let tx = self.tx.clone();
            let line_name = name.clone();
            let expected_token = token.clone();
            std::thread::spawn(move || {
                use windows::Win32::Foundation::HANDLE;
                use windows::Win32::System::Pipes::ConnectNamedPipe;
                let handle = HANDLE(server_handle as *mut core::ffi::c_void);
                unsafe {
                    let _ = ConnectNamedPipe(handle, None);
                }
                let mut buffer = [0u8; 4096];
                let mut leftover = String::new();
                let mut authed = false;
                let mut hello_sent = false;
                let mut logged_pong = false;
                loop {
                    let Some(read) = pipe_read_chunk(handle, &mut buffer) else {
                        tracing::warn!(experience = %line_name, "runtime pipe reader ended (read failed/EOF)");
                        break;
                    };
                    leftover.push_str(&String::from_utf8_lossy(&buffer[..read]));
                    while let Some(pos) = leftover.find('\n') {
                        let line: String = leftover.drain(..=pos).collect();
                        let trimmed = line.trim();
                        if let Some(rest) = trimmed.strip_prefix("HELLO") {
                            authed = rest.split_whitespace().last() == Some(expected_token.as_str());
                            tracing::info!(experience = %line_name, authed, "runtime HELLO received");
                            if authed && !hello_sent {
                                hello_sent = true;
                                let _ = tx.send(ChildEvent::Hello(line_name.clone()));
                            }
                        } else if authed && trimmed.starts_with("IX ") {
                            // Inter-experience envelope (JSON). The
                            // supervisor routes it in the main loop;
                            // oversize lines are dropped here.
                            if trimmed.len() > 1_048_576 {
                                tracing::warn!(experience = %line_name, len = trimmed.len(), "oversize inter-experience line dropped");
                            } else {
                                tracing::debug!(experience = %line_name, len = trimmed.len(), "inter-experience line received by supervisor reader");
                                let rest = &trimmed[3..];
                                let _ = tx.send(ChildEvent::InterExp(line_name.clone(), rest.to_string()));
                            }
                        } else if authed && trimmed.starts_with("STATS") {
                            let rest = &trimmed[5..];
                            // frame_ms fps js_last_ms js_max_ms
                            let nums: Vec<f64> = rest
                                .split_whitespace()
                                .filter_map(|t| t.parse::<f64>().ok())
                                .collect();
                            if nums.len() >= 4 {
                                let _ = tx.send(ChildEvent::Stats(
                                    line_name.clone(),
                                    nums[0],
                                    nums[1],
                                    nums[2],
                                    nums[3],
                                ));
                            }
                        } else if authed && trimmed == "HEADLESS" {
                            let _ = tx.send(ChildEvent::Headless(line_name.clone()));
                        } else if authed && trimmed.contains("PONG") {
                            if !logged_pong {
                                tracing::info!(experience = %line_name, "runtime heartbeat received");
                                logged_pong = true;
                            }
                            let _ = tx.send(ChildEvent::Pong(line_name.clone()));
                        } else if trimmed.contains("\"t\":") {
                            tracing::warn!(experience = %line_name, line = %trimmed.chars().take(80).collect::<String>(), "ix-like up-pipe line NOT classified (possible interleave/corruption)");
                        } else {
                            tracing::warn!(experience = %line_name, line = %trimmed.chars().take(48).collect::<String>(), "up-pipe line NOT classified (no HELLO/IX/STATS/HEADLESS/PONG match)");
                        }
                    }
                }
                // Reader thread owned this handle; close it.
                close_handle_usize(handle.0 as usize);
            });
        }
        self.running.push(Running {
            name: name.clone(),
            path,
            proc: proc_handle,
            pipe_handle: down_handle,
            last_pong: Instant::now(),
            warned_stale: false,
            sandboxed,
            cpu_percent: 0.0,
            mem_working_bytes: 0,
            mem_private_bytes: 0,
            cpu_prev: None,
            frame_ms: 0.0,
            fps: 0.0,
            js_last_ms: 0.0,
            js_max_ms: 0.0,
            headless: false,
            last_profile: Instant::now()
                .checked_sub(Duration::from_millis(600))
                .unwrap_or_else(Instant::now),
            last_disk_check: Instant::now(),
            disk_warned: false,
        });
        self.status = if sandboxed {
            format!("{name} starting (sandboxed)")
        } else {
            format!("{name} starting...")
        };
        self.dirty = true;
    }

    fn stop(&mut self, name: &str) {
        if let Some(index) = self.running_by_name(name) {
            let mut running = self.running.remove(index);
            self.ix_fail_instance(name);
            // Ask politely first: STOP on the down-pipe makes the child
            // exit(0) itself. Hard-kill only if it ignores us (~1.5s).
            let mut exited = running.pipe_handle == 0;
            if !exited {
                let _ = pipe_write(
                    windows::Win32::Foundation::HANDLE(
                        running.pipe_handle as *mut core::ffi::c_void,
                    ),
                    b"STOP\n",
                );
                for _ in 0..30 {
                    if running.proc.try_wait().is_some() {
                        exited = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            if !exited {
                running.proc.kill();
            }
            running.proc.close();
            close_handle_usize(running.pipe_handle);
            self.status = format!("{name} stopped");
            self.dirty = true;
        }
    }

    fn toggle_entry(&mut self, entry_index: usize) {
        let Some(entry) = self.entries.get(entry_index).cloned() else {
            return;
        };
        if self.running_by_name(&entry.name).is_some() {
            self.stop(&entry.name);
        } else {
            self.launch(entry.path.clone());
        }
    }

    fn open_editor(&mut self, path: PathBuf) {
        if self.open_editors.contains(&path) {
            self.status = "editor already open for this experience".to_string();
            self.dirty = true;
            return;
        }
        let launcher_hwnd = self
            .launcher
            .and_then(engine_win::hwnd_of)
            .unwrap_or_else(|| {
                #[cfg(windows)]
                {
                    SLINT_LAUNCHER_HWND.load(std::sync::atomic::Ordering::SeqCst)
                }
                #[cfg(not(windows))]
                {
                    0
                }
            });
        self.open_editors.push(path.clone());
        let data_root = self.data_root.clone();
        let prefer_web = self.settings.wants_webview2_editor();
        std::thread::spawn(move || editor_thread(path, launcher_hwnd, data_root, prefer_web));
        self.status = "editor opening...".to_string();
        self.dirty = true;
    }

    fn create_experience(&mut self) {
        let mut name = "new-experience".to_string();
        let mut suffix = 2u32;
        while self.experiences_dir.join(&name).exists() {
            name = format!("new-experience-{suffix}");
            suffix += 1;
        }
        let dir = self.experiences_dir.join(&name);
        let result = std::fs::create_dir_all(&dir)
            .and_then(|_| std::fs::write(dir.join("main.js"), NEW_EXPERIENCE_TEMPLATE));
        match result {
            Ok(()) => {
                self.entries = scan_entries(&self.experiences_dir);
                if let Some(index) = self.entries.iter().position(|e| e.name == name) {
                    self.selected = Some(index);
                    self.ensure_selected_visible();
                }
                self.status = format!("created {name}");
                self.open_editor(dir);
            }
            Err(e) => {
                self.status = format!("could not create experience: {e}");
            }
        }
        self.dirty = true;
    }

    fn delete_selected(&mut self) {
        let Some(selected) = self.selected else {
            self.status = "select an experience first".to_string();
            self.dirty = true;
            return;
        };
        let Some(entry) = self.entries.get(selected).cloned() else {
            return;
        };
        if self.running_by_name(&entry.name).is_some() {
            self.status = format!("{} is running — stop it before deleting", entry.name);
            self.dirty = true;
            return;
        }
        if self.delete_armed.as_deref() != Some(entry.name.as_str()) {
            self.delete_armed = Some(entry.name.clone());
            self.status = format!("Delete {}? Click Delete again to confirm", entry.name);
            self.dirty = true;
            return;
        }
        let result = if entry.path.is_dir() {
            std::fs::remove_dir_all(&entry.path)
        } else {
            std::fs::remove_file(&entry.path)
        };
        self.delete_armed = None;
        match result {
            Ok(()) => {
                self.entries = scan_entries(&self.experiences_dir);
                self.selected = None;
                self.scroll = 0;
                self.status = format!("deleted {}", entry.name);
            }
            Err(e) => {
                self.status = format!("delete failed: {e}");
            }
        }
        self.dirty = true;
    }

    fn run_pasted(&mut self, save_as: bool) {
        let text = if self.paste_hwnd != 0 {
            read_edit_text(self.paste_hwnd)
        } else {
            self.paste_override.clone()
        };
        if text.trim().is_empty() {
            self.status = "paste JavaScript in the box first".to_string();
            self.dirty = true;
            return;
        }
        if save_as {
            let raw = if self.query.trim().is_empty() {
                "pasted-experience".to_string()
            } else {
                self.query.trim().to_string()
            };
            let name = sanitize_name(&raw);
            let dir = self.experiences_dir.join(&name);
            let result = std::fs::create_dir_all(&dir)
                .and_then(|_| std::fs::write(dir.join("main.js"), &text));
            match result {
                Ok(()) => {
                    self.entries = scan_entries(&self.experiences_dir);
                    if let Some(index) = self.entries.iter().position(|e| e.name == name) {
                        self.selected = Some(index);
                        self.ensure_selected_visible();
                    }
                    self.status = format!("saved as {name}");
                }
                Err(e) => {
                    self.status = format!("save failed: {e}");
                }
            }
        } else {
            let dir = self.data_root.join("quickrun");
            let file = dir.join("pasted.js");
            if let Err(e) = std::fs::create_dir_all(&dir)
                .and_then(|_| std::fs::write(&file, &text))
            {
                self.status = format!("could not stage pasted script: {e}");
                self.dirty = true;
                return;
            }
            self.status = "running pasted JavaScript".to_string();
            self.launch(file);
            return;
        }
        self.dirty = true;
    }

    fn toggle_launcher_visible(&mut self) {
        let Some(launcher) = self.launcher else { return };
        self.launcher_visible = !self.launcher_visible;
        let _ = engine_win::set_visible(launcher, self.launcher_visible);
        self.dirty = true;
    }

    /// WM_CLOSE veto for the launcher: hide instead of exiting, so running
    /// experiences (and their heartbeats) continue. Reopen via tray icon
    /// click or Ctrl+Alt+Space; exit for real from the tray right-click.
    fn on_launcher_close(&mut self, id: WindowId) -> bool {
        if Some(id) == self.launcher {
            let _ = engine_win::set_visible(id, false);
            self.launcher_visible = false;
            self.status = "FluidOS hidden — tray icon or Ctrl+Alt+Space to reopen".to_string();
            self.dirty = true;
            true
        } else {
            false
        }
    }

    fn on_tick(&mut self) {
        let mut changed = false;
        // Poll the native search box; a changed query resets scrolling.
        let searched = if self.search_hwnd != 0 {
            read_edit_text(self.search_hwnd)
        } else {
            self.query.clone()
        };
        if searched != self.query {
            self.query = searched;
            self.scroll = 0;
            changed = true;
        }
        while let Ok(event) = self.rx.try_recv() {
            match event {
                ChildEvent::Pong(name) => {
                    if let Some(index) = self.running_by_name(&name) {
                        self.running[index].last_pong = Instant::now();
                        self.running[index].warned_stale = false;
                    }
                }
                ChildEvent::Log(name, line) => {
                    self.append_log(&name, &line);
                    self.status = format!("{name}: {line}");
                    changed = true;
                }
                ChildEvent::Stats(name, frame_ms, fps, js_last, js_max) => {
                    if let Some(index) = self.running_by_name(&name) {
                        let r = &mut self.running[index];
                        r.frame_ms = frame_ms;
                        r.fps = fps;
                        r.js_last_ms = js_last;
                        if js_max > r.js_max_ms {
                            r.js_max_ms = js_max;
                        }
                    }
                }
                ChildEvent::Headless(name) => {
                    if let Some(index) = self.running_by_name(&name) {
                        if !self.running[index].headless {
                            self.running[index].headless = true;
                            tracing::info!(experience = %name, "runtime staying alive headless");
                            changed = true;
                        }
                    }
                }
                ChildEvent::Hello(name) => {
                    self.ix_drain_mailbox(&name);
                }
                ChildEvent::InterExp(name, payload) => {
                    self.handle_ix(&name, &payload);
                }
            }
        }
        let mut i = 0;
        let mut stale_kills: Vec<String> = Vec::new();
        while i < self.running.len() {
            if let Some(code) = self.running[i].proc.try_wait() {
                let name = self.running[i].name.clone();
                tracing::info!(experience = %name, code, "runtime exited");
                if code != 0 {
                    // Auto-capture before removal (state still attached).
                    self.capture_diagnostics("exit-nonzero", Some(&name));
                }
                let running = self.running.remove(i);
                self.ix_fail_instance(&name);
                running.proc.close();
                close_handle_usize(running.pipe_handle);
                let code_text = if code >= 0 {
                    code.to_string()
                } else {
                    "terminated".to_string()
                };
                self.status = format!("{name} exited ({code_text})");
                changed = true;
            } else {
                let stale_for = self.running[i].last_pong.elapsed();
                if stale_for > Duration::from_secs(30) {
                    stale_kills.push(self.running[i].name.clone());
                } else if !self.running[i].warned_stale && stale_for > Duration::from_secs(12) {
                    self.running[i].warned_stale = true;
                    self.status = format!(
                        "{} is not responding — will be killed if it stays stuck",
                        self.running[i].name
                    );
                    changed = true;
                }
                i += 1;
            }
        }
        // Inter-experience request deadlines (supervisor backstop;
        // the sender's JS timer usually fires first).
        {
            let now = Instant::now();
            let expired: Vec<u64> = self
                .ix_pending
                .iter()
                .filter(|(_, p)| now >= p.deadline)
                .map(|(id, _)| *id)
                .collect();
            for id in expired {
                if let Some(p) = self.ix_pending.remove(&id) {
                    tracing::warn!(experience = %p.sender, "inter-experience request timed out");
                    self.ix_reject(&p.sender, p.sender_corr, "request timed out");
                }
            }
        }
        for name in stale_kills {
            // Auto-capture the hang snapshot before killing.
            self.capture_diagnostics("hang-no-heartbeat-30s", Some(&name));
            self.append_log(&name, "supervisor: killed (no heartbeat for 30s)");
            self.stop(&name);
            self.status = format!("killed {name} (not responding)");
            changed = true;
        }
        if self.sample_profiles() {
            changed = true;
        }
        if changed || self.dirty {
            self.draw();
            self.dirty = false;
        }
    }

    // --- Inter-experience messaging (supervisor-brokered) ---
    // Wire format: one JSON object per pipe line. Runtime -> supervisor
    // arrives as ChildEvent::InterExp; supervisor -> runtime goes out
    // the down-pipe as `IX <json>`. Sender identity is stamped here
    // (instance + folder name from the registry), never trusted from
    // the payload. Direct sends to stopped experiences are mailboxed
    // (data/<folder>/inbox.json, cap 100) and drained on HELLO;
    // broadcasts are ephemeral (live/headless only, no mailbox).
    // Requests are correlations: the supervisor assigns req ids,
    // first response wins, 15s deadline backstop.

    fn ix_now_ms() -> u64 {
        ix::ix_now_ms()
    }

    fn ix_folder_of(&self, index: usize) -> String {
        experience_name(&self.running[index].path)
    }

    fn ix_write_to(&self, instance: &str, envelope: &serde_json::Value) {
        let kind = envelope.get("t").and_then(|v| v.as_str()).unwrap_or("?");
        let Some(index) = self.running_by_name(instance) else {
            tracing::warn!(experience = %instance, kind = %kind, "inter-experience write skipped: instance not running");
            return;
        };
        let handle = self.running[index].pipe_handle;
        if handle == 0 {
            tracing::warn!(experience = %instance, kind = %kind, "inter-experience write skipped: no pipe handle");
            return;
        }
        let line = format!(
            "IX {}\n",
            serde_json::to_string(envelope).unwrap_or_default()
        );
        if !pipe_write(
            windows::Win32::Foundation::HANDLE(handle as *mut core::ffi::c_void),
            line.as_bytes(),
        ) {
            tracing::warn!(experience = %instance, kind = %kind, bytes = line.len(), "inter-experience pipe write failed; message lost");
        } else {
            tracing::debug!(experience = %instance, kind = %kind, bytes = line.len(), "inter-experience message written to runtime");
        }
    }

    fn ix_reject(&self, instance: &str, corr: u64, error: &str) {
        self.ix_write_to(
            instance,
            &serde_json::json!({"t": "resperr", "corr": corr, "error": error}),
        );
    }

    fn ix_messaging_denied(&self, folder: &str) -> bool {
        self.load_denies(folder).iter().any(|d| d == "messaging")
    }

    fn ix_mailbox_path(&self, folder: &str) -> PathBuf {
        ix::mailbox_path(&self.data_root, folder)
    }

    fn ix_mailbox_append(&self, folder: &str, envelope: serde_json::Value) -> bool {
        let path = self.ix_mailbox_path(folder);
        ix::mailbox_append(&path, folder, envelope)
    }

    fn ix_drain_mailbox(&mut self, instance: &str) {
        let Some(index) = self.running_by_name(instance) else { return };
        let folder = self.ix_folder_of(index);
        let path = self.ix_mailbox_path(&folder);
        if self.ix_messaging_denied(&folder) {
            // Permission off: queued mail is dropped, not held.
            ix::mailbox_clear(&path);
            return;
        }
        let items = ix::mailbox_load(&path);
        if items.is_empty() {
            return;
        }
        for env in &items {
            self.ix_write_to(
                instance,
                &ix::deliver_envelope(
                    env.get("from").cloned().unwrap_or(serde_json::Value::Null),
                    env.get("at").cloned().unwrap_or(serde_json::Value::Null),
                    env.get("data").cloned().unwrap_or(serde_json::Value::Null),
                ),
            );
        }
        ix::mailbox_clear(&path);
        tracing::info!(experience = %instance, folder = %folder, count = items.len(), "delivered queued inter-experience messages");
    }

    /// Fail pendings involving a departing instance: requests FROM it
    /// die silently (its pipe is gone); requests TO it get an error
    /// response at the requester unless another responder remains.
    fn ix_fail_instance(&mut self, instance: &str) {
        let mut failed: Vec<(String, u64)> = Vec::new();
        let mut remove_ids: Vec<u64> = Vec::new();
        for (id, p) in self.ix_pending.iter_mut() {
            if p.sender == instance {
                remove_ids.push(*id);
            } else if p.responders.remove(instance) && p.responders.is_empty() {
                failed.push((p.sender.clone(), p.sender_corr));
                remove_ids.push(*id);
            }
        }
        for id in remove_ids {
            self.ix_pending.remove(&id);
        }
        for (sender, corr) in failed {
            self.ix_reject(&sender, corr, "experience stopped");
        }
    }

    fn handle_ix(&mut self, from_instance: &str, payload: &str) {
        let obj: serde_json::Value = match serde_json::from_str(payload) {
            Ok(v) => v,
            Err(_) => {
                tracing::warn!(experience = %from_instance, "malformed inter-experience message dropped");
                return;
            }
        };
        let Some(sender_idx) = self.running_by_name(from_instance) else { return };
        let sender_folder = self.ix_folder_of(sender_idx);
        let t = obj.get("t").and_then(|v| v.as_str()).unwrap_or("").to_string();
        tracing::debug!(experience = %from_instance, folder = %sender_folder, kind = %t, "inter-experience message entered supervisor routing");
        let corr = obj.get("corr").and_then(|v| v.as_u64());
        let data = obj.get("data").cloned().unwrap_or(serde_json::Value::Null);
        if ix::payload_too_large(&data) {
            tracing::warn!(experience = %from_instance, kind = %t, "oversize inter-experience payload dropped");
            if let Some(c) = corr {
                self.ix_reject(from_instance, c, "message too large (max 64 KiB)");
            }
            return;
        }
        if self.ix_messaging_denied(&sender_folder) {
            tracing::warn!(experience = %from_instance, folder = %sender_folder, kind = %t, "inter-experience message dropped: sender messaging permission off");
            if let Some(c) = corr {
                self.ix_reject(from_instance, c, "permission 'messaging' is off for this experience");
            }
            return;
        }
        let at = Self::ix_now_ms();
        match t.as_str() {
            "send" | "request" => {
                let Some(to) = obj.get("to").and_then(|v| v.as_str()).map(str::to_string) else {
                    tracing::warn!(experience = %from_instance, "inter-experience send without target dropped");
                    return;
                };
                let is_request = t == "request" && corr.is_some();
                if self.ix_messaging_denied(&to) {
                    tracing::warn!(experience = %to, "inter-experience message dropped: receiver messaging permission off");
                    if is_request {
                        self.ix_reject(from_instance, corr.unwrap(), "permission 'messaging' is off for that experience");
                    }
                    return;
                }
                let targets: Vec<String> = self
                    .running
                    .iter()
                    .filter(|r| experience_name(&r.path) == to)
                    .map(|r| r.name.clone())
                    .collect();
                if targets.is_empty() {
                    if is_request {
                        self.ix_reject(from_instance, corr.unwrap(), &format!("experience '{to}' is not running"));
                    } else if self.entries.iter().any(|e| experience_name(&e.path) == to) {
                        let queued = self.ix_mailbox_append(
                            &to,
                            serde_json::json!({"from": sender_folder, "at": at, "data": data}),
                        );
                        if queued {
                            tracing::info!(experience = %from_instance, to = %to, "inter-experience message queued for stopped experience");
                        }
                    } else {
                        tracing::warn!(experience = %from_instance, to = %to, "inter-experience message to unknown experience dropped");
                    }
                    return;
                }
                tracing::debug!(experience = %from_instance, folder = %sender_folder, kind = %t, to = %to, targets = targets.len(), "inter-experience message routed");
                if is_request {
                    self.ix_seq += 1;
                    let req_id = self.ix_seq;
                    self.ix_pending.insert(
                        req_id,
                        ix::IxPending {
                            sender: from_instance.to_string(),
                            sender_corr: corr.unwrap(),
                            responders: targets.iter().cloned().collect(),
                            deadline: ix::ix_deadline(),
                        },
                    );
                    for target in &targets {
                        self.ix_write_to(
                            target,
                            &serde_json::json!({"t": "request", "req": req_id, "from": sender_folder, "at": at, "data": data}),
                        );
                    }
                } else {
                    for target in &targets {
                        self.ix_write_to(
                            target,
                            &serde_json::json!({"t": "deliver", "from": sender_folder, "at": at, "data": data}),
                        );
                    }
                }
            }
            "broadcast" => {
                tracing::debug!(experience = %from_instance, folder = %sender_folder, running = self.running.len(), "inter-experience broadcast routed");
                let names: Vec<String> = self.running.iter().map(|r| r.name.clone()).collect();
                for name in names {
                    if name == from_instance {
                        continue;
                    }
                    let Some(idx) = self.running_by_name(&name) else { continue };
                    let folder = self.ix_folder_of(idx);
                    if self.ix_messaging_denied(&folder) {
                        continue;
                    }
                    self.ix_write_to(
                        &name,
                        &serde_json::json!({"t": "deliver", "from": sender_folder, "at": at, "data": data}),
                    );
                }
            }
            "response" | "resperr" => {
                let Some(req_id) = obj.get("req").and_then(|v| v.as_u64()) else { return };
                let Some(pending) = self.ix_pending.remove(&req_id) else { return };
                if t == "response" {
                    self.ix_write_to(
                        &pending.sender,
                        &serde_json::json!({"t": "response", "corr": pending.sender_corr, "data": data}),
                    );
                } else {
                    let error = obj
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("request failed");
                    self.ix_reject(&pending.sender, pending.sender_corr, error);
                }
            }
            "list" => {
                let Some(c) = corr else { return };
                let mut folders: Vec<String> = Vec::new();
                for e in &self.entries {
                    let f = experience_name(&e.path);
                    if !folders.contains(&f) {
                        folders.push(f);
                    }
                }
                for r in &self.running {
                    let f = experience_name(&r.path);
                    if !folders.contains(&f) {
                        folders.push(f);
                    }
                }
                let mut list: Vec<serde_json::Value> = Vec::new();
                for f in &folders {
                    let insts: Vec<&Running> = self
                        .running
                        .iter()
                        .filter(|r| experience_name(&r.path) == *f)
                        .collect();
                    if insts.is_empty() {
                        list.push(serde_json::json!({"name": f, "instance": null, "running": false, "headless": false}));
                    } else {
                        for r in insts {
                            list.push(serde_json::json!({"name": f, "instance": r.name, "running": true, "headless": r.headless}));
                        }
                    }
                }
                self.ix_write_to(
                    from_instance,
                    &serde_json::json!({"t": "response", "corr": c, "data": list}),
                );
            }
            other => {
                tracing::warn!(experience = %from_instance, kind = %other, "unknown inter-experience message kind dropped");
            }
        }
    }

    fn on_event(&mut self, ev: UiEvent) {
        if Some(ev.window_id) != self.launcher {
            return;
        }
        match ev.kind {
            UiEventKind::MouseDown => {
                let (x, y) = (ev.x as f32, ev.y as f32);
                let mut action: Option<(usize, HitAction)> = None;
                for hit in &self.hits {
                    if x >= hit.x && x < hit.x + hit.w && y >= hit.y && y < hit.y + hit.h {
                        action = Some((hit.entry, hit.action));
                        break;
                    }
                }
                if let Some((entry, what)) = action {
                    if entry < self.entries.len() {
                        if self.selected != Some(entry) {
                            self.delete_armed = None;
                        }
                        self.selected = Some(entry);
                    }
                    match what {
                        HitAction::ToggleRun => self.toggle_entry(entry),
                        HitAction::Permission(cap) => self.toggle_permission(entry, cap),
                        HitAction::ToggleShowAllCaps => {
                            self.show_all_caps = !self.show_all_caps;
                            self.panel_scroll = 0;
                            self.dirty = true;
                        }
                        HitAction::CycleExpFetchCap => self.cycle_exp_limit(entry, 0),
                        HitAction::CycleExpDownloadCap => self.cycle_exp_limit(entry, 1),
                        HitAction::CycleExpStreamCap => self.cycle_exp_limit(entry, 2),
                        HitAction::CycleExpCpuCap => self.cycle_exp_limit(entry, 3),
                        HitAction::CycleExpDiskCap => self.cycle_exp_limit(entry, 4),
                        HitAction::ToggleSandbox => self.toggle_sandbox(entry),
                        HitAction::ToggleWrite => self.toggle_write(entry),
                        HitAction::Edit => {
                            if let Some(entry_data) = self.entries.get(entry).cloned() {
                                if entry_data.path.is_dir() {
                                    self.open_editor(entry_data.path.clone());
                                } else {
                                    self.status =
                                        "editor works on experience folders; this is a single .js file".to_string();
                                    self.dirty = true;
                                }
                            }
                        }
                        HitAction::Refresh => {
                            self.entries = scan_entries(&self.experiences_dir);
                            if let Some(selected) = self.selected {
                                if selected >= self.entries.len() {
                                    self.selected = None;
                                }
                            }
                            self.scroll = 0;
                            self.delete_armed = None;
                            self.status =
                                format!("found {} experience(s)", self.entries.len());
                            self.dirty = true;
                        }
                        HitAction::NewExp => self.create_experience(),
                        HitAction::DeleteExp => self.delete_selected(),
                        HitAction::ScrollUp => {
                            self.scroll = self.scroll.saturating_sub(1);
                            self.dirty = true;
                        }
                        HitAction::ScrollDown => {
                            self.scroll += 1;
                            self.dirty = true;
                        }
                        HitAction::PanelScrollUp => {
                            self.panel_scroll = self.panel_scroll.saturating_sub(1);
                            self.dirty = true;
                        }
                        HitAction::PanelScrollDown => {
                            self.panel_scroll += 1;
                            self.dirty = true;
                        }
                        HitAction::SettingsScrollUp => {
                            self.settings_scroll = self.settings_scroll.saturating_sub(1);
                            self.dirty = true;
                        }
                        HitAction::SettingsScrollDown => {
                            self.settings_scroll += 1;
                            self.dirty = true;
                        }
                        HitAction::PasteRun => self.run_pasted(false),
                        HitAction::SaveAsPaste => self.run_pasted(true),
                        HitAction::ToggleStartup => self.toggle_startup(entry),
                        HitAction::OpenSettings => self.set_view(ViewMode::Settings),
                        HitAction::CloseSettings => self.set_view(ViewMode::Launcher),
                        HitAction::ToggleAutostart => self.set_autostart_toggle(),
                        HitAction::CycleLanguage => {
                            self.settings.language = if self.settings.language == "auto" {
                                "en".to_string()
                            } else {
                                "auto".to_string()
                            };
                            let effective = resolve_language(
                                &self.settings.language,
                                unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() },
                            );
                            if self.persist_settings() {
                                self.status = format!(
                                    "language: {} (effective: {effective}; English only today)",
                                    self.settings.language
                                );
                            }
                            self.dirty = true;
                        }
                        HitAction::CycleRender => {
                            self.settings.render_backend = if self.settings.wants_dcomp() {
                                "hwnd".to_string()
                            } else {
                                "dcomp".to_string()
                            };
                            if self.persist_settings() {
                                self.status = format!(
                                    "render backend: {} (applies to experiences launched afterwards)",
                                    self.settings.render_backend
                                );
                            }
                            self.dirty = true;
                        }
                        HitAction::CycleSandbox => {
                            self.settings.sandbox = if self.settings.wants_restricted_sandbox() {
                                "job".to_string()
                            } else {
                                "restricted".to_string()
                            };
                            if self.persist_settings() {
                                self.status = format!(
                                    "sandbox: {} (applies to experiences launched afterwards)",
                                    self.settings.sandbox
                                );
                            }
                            self.dirty = true;
                        }
                        HitAction::CycleEditor => {
                            self.settings.editor = if self.settings.wants_webview2_editor() {
                                "richedit".to_string()
                            } else {
                                "webview2".to_string()
                            };
                            if self.persist_settings() {
                                self.status = format!(
                                    "editor: {} (applies to editors opened afterwards)",
                                    self.settings.editor
                                );
                            }
                            self.dirty = true;
                        }
                        HitAction::CycleTheme => {
                            self.settings.theme =
                                match self.settings.theme_mode() {
                                    "dark" => "light".to_string(),
                                    "light" => "system".to_string(),
                                    _ => "dark".to_string(),
                                };
                            if self.persist_settings() {
                                self.status = format!(
                                    "theme: {} (applied live to open editors)",
                                    self.settings.theme
                                );
                            }
                            push_theme_to_editors(self.settings.theme_mode());
                            self.theme_dirty = true;
                            self.dirty = true;
                        }
                        HitAction::CycleFetchCap => {
                            self.settings.fetch_mb =
                                next_ladder(self.settings.fetch_mb, &FETCH_MB_LADDER);
                            if self.persist_settings() {
                                self.status = format!(
                                    "max fetch (memory): {} (per-experience caps clamp to this)",
                                    fmt_mb(self.settings.fetch_mb),
                                );
                            }
                            self.dirty = true;
                        }
                        HitAction::CycleDownloadCap => {
                            self.settings.download_mb =
                                next_ladder(self.settings.download_mb, &DOWNLOAD_MB_LADDER);
                            if self.persist_settings() {
                                self.status = format!(
                                    "max download (disk): {} (per-experience caps clamp to this)",
                                    fmt_mb(self.settings.download_mb),
                                );
                            }
                            self.dirty = true;
                        }
                        HitAction::CycleStreamCap => {
                            self.settings.stream_mb =
                                next_ladder(self.settings.stream_mb, &DOWNLOAD_MB_LADDER);
                            if self.persist_settings() {
                                self.status = format!(
                                    "max stream total: {} (per-experience caps clamp to this)",
                                    fmt_mb(self.settings.stream_mb),
                                );
                            }
                            self.dirty = true;
                        }
                        HitAction::CycleCpuCap => {
                            self.settings.cpu_limit =
                                next_ladder(self.settings.cpu_limit, &CPU_X100_LADDER);
                            if self.persist_settings() {
                                self.status = format!(
                                    "max CPU per experience: {} (per-experience caps clamp to this)",
                                    fmt_cores(self.settings.cpu_limit),
                                );
                            }
                            self.dirty = true;
                        }
                        HitAction::CycleDiskCap => {
                            self.settings.disk_limit_mb =
                                next_ladder(self.settings.disk_limit_mb, &DISK_MB_LADDER);
                            if self.persist_settings() {
                                self.status = format!(
                                    "max disk data per experience: {} (per-experience caps clamp to this)",
                                    fmt_mb(self.settings.disk_limit_mb),
                                );
                            }
                            self.dirty = true;
                        }
                        HitAction::ToggleFailClosed => {
                            self.settings.sandbox_fail_closed =
                                !self.settings.sandbox_fail_closed;
                            if self.persist_settings() {
                                self.status = format!(
                                    "sandbox fail-closed: {} (failed sandbox spawns refuse to launch instead of falling back)",
                                    if self.settings.sandbox_fail_closed {
                                        "ON"
                                    } else {
                                        "OFF"
                                    },
                                );
                            }
                            self.dirty = true;
                        }
                        HitAction::SaveSettings => {
                            let text = read_edit_text(self.settings_edit_hwnd).trim().to_string();
                            self.settings.data_dir_override =
                                if text.is_empty() { None } else { Some(text) };
                            if self.persist_settings() {
                                self.status =
                                    "settings saved — restart FluidOS to apply a changed data folder".to_string();
                            }
                            self.dirty = true;
                        }
                        HitAction::ExportDiagnostics => {
                            self.capture_diagnostics("manual-export", None)
                        }
                        HitAction::ExportLogTail => self.export_log_tail(),
                    }
                } else if let Some(entry) = self.row_at(y) {
                    self.selected = Some(entry);
                    self.delete_armed = None;
                    self.dirty = true;
                }
            }
            UiEventKind::MouseDoubleClick => {
                if let Some(entry) = self.row_at(ev.y as f32) {
                    self.selected = Some(entry);
                    self.toggle_entry(entry);
                }
            }
            UiEventKind::AppMessage => {
                if ev.key_code == APP_CODE_EDITOR_RUN {
                    if let Some(path) = PENDING_EDITOR_RUN.lock().unwrap().take() {
                        let name = experience_name(&path);
                        if self.running_by_name(&name).is_some() {
                            self.stop(&name);
                        }
                        self.launch(path);
                    }
                } else if ev.key_code == APP_CODE_EDITOR_CLOSED {
                    if let Some(path) = PENDING_EDITOR_CLOSED.lock().unwrap().take() {
                        self.open_editors.retain(|p| p != &path);
                    }
                } else if ev.key_code == APP_CODE_THEME {
                    if let Some(mode) = PENDING_THEME.lock().unwrap().take() {
                        self.settings.theme = mode;
                        if self.persist_settings() {
                            self.status = format!(
                                "theme: {} (applied live to the open editor)",
                                self.settings.theme
                            );
                        }
                        self.theme_dirty = true;
                        push_theme_to_editors(self.settings.theme_mode());
                        self.dirty = true;
                    }
                }
            }
            UiEventKind::HotKey => {
                self.toggle_launcher_visible();
            }
            UiEventKind::TrayCallback => {
                // key_code = mouse message (low word of lparam).
                match ev.key_code {
                    0x0202 => self.toggle_launcher_visible(), // WM_LBUTTONUP
                    0x0205 => {
                        // WM_RBUTTONUP: popup menu (Open / Exit). Exit is
                        // the real quit (bypasses the close veto because
                        // DestroyWindow is called directly).
                        if let Some(launcher) = self.launcher {
                            let hwnd = engine_win::hwnd_of(launcher).map(|ptr| {
                                windows::Win32::Foundation::HWND(ptr as *mut core::ffi::c_void)
                            });
                            if let Some(hwnd) = hwnd {
                                tracing::debug!(visible = self.launcher_visible, "tray menu: right-click received");
                                match show_tray_menu(hwnd, self.launcher_visible) {
                                    TRAY_MENU_OPEN => {
                                        tracing::debug!("tray menu: Open selected");
                                        if !self.launcher_visible {
                                            self.toggle_launcher_visible();
                                        }
                                    }
                                    TRAY_MENU_EXIT => {
                                        tracing::debug!("tray menu: Exit selected");
                                        if self.tray_added {
                                            remove_tray_icon(hwnd);
                                            self.tray_added = false;
                                        }
                                        let _ = engine_win::close_window(launcher);
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            UiEventKind::SettingChange => {
                // Windows light/dark toggled: in System mode the
                // launcher (palette + title bar) follows live.
                if self.settings.theme_mode() == "system" {
                    self.theme_dirty = true;
                    self.dirty = true;
                }
            }
            _ => {}
        }
        if self.dirty {
            self.draw();
            self.dirty = false;
        }
        if self.theme_dirty {
            // Caption last, one frame later: the caption repaint is
            // synchronous while the body just drawn presents async
            // (DComp commit at vsync). Applying the caption in the same
            // instant makes the header visibly lead the body by a frame;
            // a short pause lets the body present first so both land
            // together.
            std::thread::sleep(std::time::Duration::from_millis(33));
            self.apply_launcher_titlebar_theme();
            self.theme_dirty = false;
        }
    }

    fn row_at(&self, y: f32) -> Option<usize> {
        if y < ROW_Y0 {
            return None;
        }
        let visible_row = ((y - ROW_Y0) / ROW_H) as usize;
        if visible_row >= 4 {
            return None;
        }
        self.display_indices().get(self.scroll + visible_row).copied()
    }

    fn draw(&mut self) {
        let Some(launcher) = self.launcher else { return };
        self.ensure_selected_visible();
        self.sync_edit_visibility();
        let mut commands: Vec<DrawCommand> = Vec::new();
        let mut hits: Vec<Hit> = Vec::new();
        let pal = launcher_palette(self.settings.editor_effective_dark(windows_system_dark()));
        commands.push(DrawCommand::Clear(pal.bg));
        commands.push(DrawCommand::Text {
            content: "FluidOS".to_string(),
            x: 28.0,
            y: 20.0,
            width: 400.0,
            height: 50.0,
            size: 28.0,
            color: pal.text,
        });
        // Header buttons: Refresh / New / Delete (entry = usize::MAX marks
        // non-row hits; on_event only selects real entries).
        let slate = pal.slate;
        let header_buttons = [
            ("Settings", 372.0, 82.0, HitAction::OpenSettings, slate),
            ("Refresh", 468.0, 92.0, HitAction::Refresh, slate),
            ("New", 568.0, 92.0, HitAction::NewExp, slate),
            (
                "Delete",
                668.0,
                64.0,
                HitAction::DeleteExp,
                if self.delete_armed.is_some() {
                    pal.orange
                } else {
                    slate
                },
            ),
        ];
        for (label, x, w, action, color) in header_buttons {
            commands.push(DrawCommand::FillRoundedRectangle {
                x,
                y: 14.0,
                width: w,
                height: 28.0,
                radius: 8.0,
                color,
            });
            commands.push(DrawCommand::Text {
                content: label.to_string(),
                x: x + 10.0,
                y: 20.0,
                width: w - 16.0,
                height: 20.0,
                size: 13.0,
                color: if action == HitAction::DeleteExp
                    && self.delete_armed.is_some()
                {
                    pal.dark_text
                } else {
                    pal.text
                },
            });
            hits.push(Hit {
                entry: usize::MAX,
                action,
                x,
                y: 14.0,
                w,
                h: 28.0,
            });
        }
        commands.push(DrawCommand::Text {
            content: "Search".to_string(),
            x: 28.0,
            y: 56.0,
            width: 60.0,
            height: 20.0,
            size: 13.0,
            color: pal.muted,
        });
        commands.push(DrawCommand::Text {
            content: "Experiences".to_string(),
            x: 404.0,
            y: 56.0,
            width: 400.0,
            height: 26.0,
            size: 14.0,
            color: pal.muted,
        });
        // Scroll buttons for the 4-row visible window over the list.
        for (label, x, action) in [("▲", 700.0, HitAction::ScrollUp), ("▼", 728.0, HitAction::ScrollDown)] {
            commands.push(DrawCommand::FillRoundedRectangle {
                x,
                y: 50.0,
                width: 26.0,
                height: 24.0,
                radius: 6.0,
                color: slate,
            });
            commands.push(DrawCommand::Text {
                content: label.to_string(),
                x: x + 7.0,
                y: 54.0,
                width: 14.0,
                height: 18.0,
                size: 12.0,
                color: pal.text,
            });
            hits.push(Hit {
                entry: usize::MAX,
                action,
                x,
                y: 50.0,
                w: 26.0,
                h: 24.0,
            });
        }
        commands.push(DrawCommand::FillRectangle {
            x: 28.0,
            y: 96.0,
            width: 704.0,
            height: 2.0,
            color: pal.orange,
        });

        if self.view == ViewMode::Settings {
            self.draw_settings(&mut commands, &mut hits);
        } else {
        if self.entries.is_empty() {
            commands.push(DrawCommand::Text {
                content: "No experiences yet".to_string(),
                x: 28.0,
                y: 150.0,
                width: 700.0,
                height: 40.0,
                size: 20.0,
                color: pal.text,
            });
            commands.push(DrawCommand::Text {
                content: "Drop an experience folder or a .js file onto this window to launch it.".to_string(),
                x: 28.0,
                y: 196.0,
                width: 700.0,
                height: 30.0,
                size: 14.0,
                color: pal.muted,
            });
            commands.push(DrawCommand::Text {
                content: format!(
                    "Experiences live in {}",
                    self.experiences_dir.display()
                ),
                x: 28.0,
                y: 230.0,
                width: 700.0,
                height: 30.0,
                size: 13.0,
                color: pal.muted,
            });
        }

        let display = self.display_indices();
        let max_scroll = display.len().saturating_sub(1);
        if self.scroll > max_scroll {
            self.scroll = max_scroll;
        }
        if !self.entries.is_empty() && display.is_empty() {
            commands.push(DrawCommand::Text {
                content: "No experiences match the search".to_string(),
                x: 28.0,
                y: 150.0,
                width: 700.0,
                height: 40.0,
                size: 20.0,
                color: pal.text,
            });
        }

        let palette = [
            Color::new(249, 115, 22, 255),
            Color::new(20, 184, 166, 255),
            Color::new(96, 150, 250, 255),
            Color::new(220, 90, 140, 255),
            Color::new(150, 200, 80, 255),
            Color::new(250, 200, 60, 255),
        ];
        for (visible_row, &index) in display.iter().skip(self.scroll).take(4).enumerate() {
            let entry = self.entries[index].clone();
            let y = ROW_Y0 + visible_row as f32 * ROW_H;
            let selected = self.selected == Some(index);
            commands.push(DrawCommand::FillRoundedRectangle {
                x: 24.0,
                y,
                width: 712.0,
                height: 50.0,
                radius: 10.0,
                color: if selected { pal.panel_sel } else { pal.panel },
            });
            // Icon tile: colored rounded square with the entry's initial.
            let tile_hash: usize = entry.name.bytes().map(|b| b as usize).sum();
            commands.push(DrawCommand::FillRoundedRectangle {
                x: 32.0,
                y: y + 7.0,
                width: 36.0,
                height: 36.0,
                radius: 8.0,
                color: palette[tile_hash % palette.len()],
            });
            commands.push(DrawCommand::Text {
                content: entry
                    .name
                    .chars()
                    .next()
                    .unwrap_or('?')
                    .to_uppercase()
                    .to_string(),
                x: 42.0,
                y: y + 13.0,
                width: 16.0,
                height: 22.0,
                size: 16.0,
                color: pal.dark_text,
            });
            commands.push(DrawCommand::Text {
                content: entry.name.clone(),
                x: 80.0,
                y: y + 5.0,
                width: 480.0,
                height: 30.0,
                size: 17.0,
                color: pal.text,
            });
            let running_index = self.running_by_name(&entry.name);
            let (status_text, status_color) = match running_index {
                Some(ri) => {
                    let r = &self.running[ri];
                    let sandbox_tag = if r.sandboxed { " · sandbox" } else { "" };
                    let headless_tag = if r.headless { " · headless" } else { "" };
                    if self.running[ri].last_pong.elapsed() > Duration::from_secs(12) {
                        ("Running — not responding".to_string(), pal.orange)
                    } else {
                        (
                            format!(
                                "Running · CPU {:.0}% · {} MB{}{}",
                                r.cpu_percent,
                                r.mem_working_bytes / (1024 * 1024),
                                sandbox_tag,
                                headless_tag
                            ),
                            pal.teal,
                        )
                    }
                }
                None => ("Stopped".to_string(), pal.muted),
            };
            commands.push(DrawCommand::Text {
                content: status_text,
                x: 80.0,
                y: y + 31.0,
                width: 480.0,
                height: 22.0,
                size: 12.0,
                color: status_color,
            });
            let (button_label, button_color, button_text) = if running_index.is_some() {
                ("Stop", Color::new(69, 26, 3, 255), pal.orange)
            } else {
                ("Launch", pal.orange, pal.dark_text)
            };
            commands.push(DrawCommand::FillRoundedRectangle {
                x: 548.0,
                y: y + 9.0,
                width: 84.0,
                height: 32.0,
                radius: 8.0,
                color: button_color,
            });
            commands.push(DrawCommand::Text {
                content: button_label.to_string(),
                x: 566.0,
                y: y + 15.0,
                width: 60.0,
                height: 24.0,
                size: 13.0,
                color: button_text,
            });
            hits.push(Hit {
                entry: index,
                action: HitAction::ToggleRun,
                x: 548.0,
                y: y + 9.0,
                w: 84.0,
                h: 32.0,
            });
            if entry.path.is_dir() {
                commands.push(DrawCommand::FillRoundedRectangle {
                    x: 644.0,
                    y: y + 9.0,
                    width: 84.0,
                    height: 32.0,
                    radius: 8.0,
                    color: pal.slate,
                });
                commands.push(DrawCommand::Text {
                    content: "Edit".to_string(),
                    x: 672.0,
                    y: y + 15.0,
                    width: 40.0,
                    height: 24.0,
                    size: 13.0,
                    color: pal.text,
                });
                hits.push(Hit {
                    entry: index,
                    action: HitAction::Edit,
                    x: 644.0,
                    y: y + 9.0,
                    w: 84.0,
                    h: 32.0,
                });
            }
        }

        // Launch-at-startup mark + profiling line for the selected
        // experience. Profiling lives in the launcher + logs only —
        // never as an overlay on experience windows.
        if let Some(selected_index) = self.selected {
            if let Some(entry) = self.entries.get(selected_index).cloned() {
                let marked = self.startup_names.iter().any(|n| n == &entry.name);
                commands.push(DrawCommand::FillRoundedRectangle {
                    x: 24.0,
                    y: 356.0,
                    width: 230.0,
                    height: 28.0,
                    radius: 8.0,
                    color: if marked {
                        pal.teal
                    } else {
                        pal.slate
                    },
                });
                commands.push(DrawCommand::Text {
                    content: format!(
                        "{}: {}",
                        ui_string("startup.toggle", "en"),
                        if marked { "ON" } else { "OFF" }
                    ),
                    x: 36.0,
                    y: 361.0,
                    width: 210.0,
                    height: 20.0,
                    size: 13.0,
                    color: if marked { pal.dark_text } else { pal.text },
                });
                hits.push(Hit {
                    entry: selected_index,
                    action: HitAction::ToggleStartup,
                    x: 24.0,
                    y: 356.0,
                    w: 230.0,
                    h: 28.0,
                });

                let profile_text = match self.running_by_name(&entry.name) {
                    Some(ri) => {
                        let r = &self.running[ri];
                        format!(
                            "CPU {:.0}% (1 core=100%) · MEM {} MB work / {} MB priv · frame {:.1} ms · {:.0} fps · JS {:.1}/{:.1} ms",
                            r.cpu_percent,
                            r.mem_working_bytes / (1024 * 1024),
                            r.mem_private_bytes / (1024 * 1024),
                            r.frame_ms,
                            r.fps,
                            r.js_last_ms,
                            r.js_max_ms
                        )
                    }
                    None => "not running — no profile".to_string(),
                };
                commands.push(DrawCommand::Text {
                    content: profile_text,
                    x: 266.0,
                    y: 361.0,
                    width: 466.0,
                    height: 20.0,
                    size: 12.0,
                    color: pal.muted,
                });
            }
        }

        // Permission toggles for the selected experience: one chip per
        // capability, teal = on. Clicking a chip flips that experience's
        // toggle and persists it immediately.
        if let Some(selected_index) = self.selected {
            if let Some(entry) = self.entries.get(selected_index).cloned() {
                let toggles = self.load_toggles(&entry.name);
                commands.push(DrawCommand::Text {
                    content: format!("Permissions - {}", entry.name),
                    x: 24.0,
                    y: 398.0,
                    width: 470.0,
                    height: 24.0,
                    size: 14.0,
                    color: pal.muted,
                });
                let cols = if CAPABILITIES.len() > 12 { 6 } else { 4 };
                let chip_pitch = if cols == 6 { 112.0 } else { 168.0 };
                let chip_w = if cols == 6 { 104.0 } else { 160.0 };
                // Scan-filter: by default only the chips this entry's
                // code actually requests are shown (Sandbox stays in the
                // header row); the toggle reveals all 19 as the fallback
                // for dynamically-dispatched APIs the scan can't see.
                let requested = self.requested_capabilities(&entry);
                let filtering = !self.show_all_caps;
                // The chips grid scrolls like the experience list:
                // 3 rows visible in the band above the limit chips,
                // so "Show all" (19 caps) can never run into them.
                let total_rows = CAPABILITIES
                    .iter()
                    .filter(|(cap, _)| !filtering || requested.iter().any(|r| r == *cap))
                    .count()
                    .div_ceil(cols);
                if self.panel_scroll_entry != selected_index {
                    self.panel_scroll = 0;
                    self.panel_scroll_entry = selected_index;
                }
                let max_panel_scroll = total_rows.saturating_sub(3);
                if self.panel_scroll > max_panel_scroll {
                    self.panel_scroll = max_panel_scroll;
                }
                commands.push(DrawCommand::FillRoundedRectangle {
                    x: 330.0,
                    y: 396.0,
                    width: 166.0,
                    height: 24.0,
                    radius: 8.0,
                    color: pal.slate,
                });
                commands.push(DrawCommand::Text {
                    content: if filtering {
                        "Show all chips".to_string()
                    } else {
                        "Requested only".to_string()
                    },
                    x: 342.0,
                    y: 401.0,
                    width: 150.0,
                    height: 18.0,
                    size: 12.0,
                    color: pal.text,
                });
                hits.push(Hit {
                    entry: selected_index,
                    action: HitAction::ToggleShowAllCaps,
                    x: 330.0,
                    y: 396.0,
                    w: 166.0,
                    h: 24.0,
                });
                let mut disp_index = 0usize;
                for (cap_index, (capability, label)) in CAPABILITIES.iter().enumerate() {
                    if filtering && !requested.iter().any(|r| r == *capability) {
                        continue;
                    }
                    let col = (disp_index % cols) as f32;
                    let row = disp_index / cols;
                    disp_index += 1;
                    if row < self.panel_scroll || row >= self.panel_scroll + 3 {
                        continue;
                    }
                    let x = 24.0 + col * chip_pitch;
                    let y = 424.0 + (row - self.panel_scroll) as f32 * 33.0;
                    let on = if *capability == "headless" {
                        self.headless_effective_host(&entry)
                    } else {
                        toggles.iter().any(|g| g == capability)
                    };
                    commands.push(DrawCommand::FillRoundedRectangle {
                        x,
                        y,
                        width: chip_w,
                        height: 28.0,
                        radius: 8.0,
                        color: if on {
                            pal.teal
                        } else {
                            pal.slate
                        },
                    });
                    commands.push(DrawCommand::Text {
                        content: format!("{} {}", label, if on { "ON" } else { "OFF" }),
                        x: x + 12.0,
                        y: y + 5.0,
                        width: chip_w - 16.0,
                        height: 20.0,
                        size: 13.0,
                        color: if on { pal.dark_text } else { pal.text },
                    });
                    hits.push(Hit {
                        entry: selected_index,
                        action: HitAction::Permission(cap_index),
                        x,
                        y,
                        w: chip_w,
                        h: 28.0,
                    });
                }
                // Scroll gutter for the chips band (right edge, clear
                // of the grid which now ends at x=688).
                for (label, y, action) in [
                    ("▲", 424.0, HitAction::PanelScrollUp),
                    ("▼", 457.0, HitAction::PanelScrollDown),
                ] {
                    commands.push(DrawCommand::FillRoundedRectangle {
                        x: 704.0,
                        y,
                        width: 32.0,
                        height: 28.0,
                        radius: 8.0,
                        color: pal.slate,
                    });
                    commands.push(DrawCommand::Text {
                        content: label.to_string(),
                        x: 713.0,
                        y: y + 5.0,
                        width: 14.0,
                        height: 18.0,
                        size: 12.0,
                        color: pal.text,
                    });
                    hits.push(Hit {
                        entry: selected_index,
                        action,
                        x: 704.0,
                        y,
                        w: 32.0,
                        h: 28.0,
                    });
                }
                // Network size-limit chips (per-experience caps;
                // the runtime clamps them to the global ceilings).
                {
                    let (lf, ld, ls, lc, lk) = self.load_limits(&entry.name);
                    let limit_chips = [
                        (
                            format!("Fetch mem: {}", fmt_mb(lf.unwrap_or(10))),
                            HitAction::CycleExpFetchCap,
                            24.0,
                            225.0,
                        ),
                        (
                            format!("Download: {}", fmt_mb(ld.unwrap_or(1024))),
                            HitAction::CycleExpDownloadCap,
                            257.0,
                            225.0,
                        ),
                        (
                            format!("Stream total: {}", fmt_mb(ls.unwrap_or(1024))),
                            HitAction::CycleExpStreamCap,
                            490.0,
                            246.0,
                        ),
                    ];
                    for (label, action, x, w) in limit_chips {
                        commands.push(DrawCommand::FillRoundedRectangle {
                            x,
                            y: 522.0,
                            width: w,
                            height: 28.0,
                            radius: 8.0,
                            color: pal.slate,
                        });
                        commands.push(DrawCommand::Text {
                            content: label,
                            x: x + 12.0,
                            y: 527.0,
                            width: w - 16.0,
                            height: 20.0,
                            size: 13.0,
                            color: pal.text,
                        });
                        hits.push(Hit {
                            entry: selected_index,
                            action,
                            x,
                            y: 522.0,
                            w,
                            h: 28.0,
                        });
                    }
                }
                // CPU / disk quota chips (per-experience presets;
                // clamped by the global ceilings in Settings).
                {
                    let (_, _, _, lc, lk) = self.load_limits(&entry.name);
                    let quota_chips = [
                        (
                            format!("CPU: {}", fmt_cores(lc.unwrap_or(200))),
                            HitAction::CycleExpCpuCap,
                            24.0,
                            225.0,
                        ),
                        (
                            format!("Disk data: {}", fmt_mb(lk.unwrap_or(256))),
                            HitAction::CycleExpDiskCap,
                            257.0,
                            225.0,
                        ),
                    ];
                    for (label, action, x, w) in quota_chips {
                        commands.push(DrawCommand::FillRoundedRectangle {
                            x,
                            y: 554.0,
                            width: w,
                            height: 28.0,
                            radius: 8.0,
                            color: pal.slate,
                        });
                        commands.push(DrawCommand::Text {
                            content: label,
                            x: x + 12.0,
                            y: 559.0,
                            width: w - 16.0,
                            height: 20.0,
                            size: 13.0,
                            color: pal.text,
                        });
                        hits.push(Hit {
                            entry: selected_index,
                            action,
                            x,
                            y: 554.0,
                            w,
                            h: 28.0,
                        });
                    }
                }
                // Sandbox + Write chips on the permissions header row.
                // Sandbox OFF = next launch runs unsandboxed (full token,
                // shown red); Write gates file/registry writes while the
                // sandbox is off (default off). The Write pill only
                // exists while the sandbox is off — sandboxed, writes
                // are confined by the sandbox itself and the toggle
                // would be inert. Neither changes any capability toggle.
                let sandbox_on =
                    effective_sandboxed(&toggles, self.settings.wants_restricted_sandbox());
                let write_on = toggles.iter().any(|g| g == "write");
                let mut pills = vec![("Sandbox", sandbox_on, HitAction::ToggleSandbox, 506.0)];
                if !sandbox_on {
                    pills.push(("Write files", write_on, HitAction::ToggleWrite, 624.0));
                }
                for (label, on, action, x) in pills {
                    let fill = if on {
                        pal.teal
                    } else if matches!(action, HitAction::ToggleSandbox) {
                        Color::new(185, 28, 28, 255)
                    } else {
                        pal.slate
                    };
                    commands.push(DrawCommand::FillRoundedRectangle {
                        x,
                        y: 394.0,
                        width: 110.0,
                        height: 26.0,
                        radius: 8.0,
                        color: fill,
                    });
                    commands.push(DrawCommand::Text {
                        content: format!("{} {}", label, if on { "ON" } else { "OFF" }),
                        x: x + 10.0,
                        y: 399.0,
                        width: 94.0,
                        height: 18.0,
                        size: 12.0,
                        color: if on { pal.dark_text } else { pal.text },
                    });
                    hits.push(Hit {
                        entry: selected_index,
                        action,
                        x,
                        y: 394.0,
                        w: 110.0,
                        h: 26.0,
                    });
                }
            }
        }

        // Pasted-JS row: native EDIT at (24,606); Save-as uses the search
        // box text as the experience name.
        commands.push(DrawCommand::Text {
            content: "Pasted JavaScript — Run executes it; Save as installs it under the search-box name:"
                .to_string(),
            x: 24.0,
            y: 586.0,
            width: 712.0,
            height: 20.0,
            size: 12.0,
            color: pal.muted,
        });
        for (label, x, action) in [
            ("Run", 552.0, HitAction::PasteRun),
            ("Save as", 644.0, HitAction::SaveAsPaste),
        ] {
            commands.push(DrawCommand::FillRoundedRectangle {
                x,
                y: 634.0,
                width: 84.0,
                height: 24.0,
                radius: 8.0,
                color: pal.orange,
            });
            commands.push(DrawCommand::Text {
                content: label.to_string(),
                x: x + 10.0,
                y: 638.0,
                width: 64.0,
                height: 18.0,
                size: 12.0,
                color: pal.dark_text,
            });
            hits.push(Hit {
                entry: usize::MAX,
                action,
                x,
                y: 634.0,
                w: 84.0,
                h: 24.0,
            });
        }
        } // end launcher view

        commands.push(DrawCommand::Text {
            content: self.status.clone(),
            x: 24.0,
            y: 672.0,
            width: 712.0,
            height: 24.0,
            size: 12.0,
            color: pal.muted,
        });
        commands.push(DrawCommand::Text {
            content: "Drop installs an experience. Ctrl+Alt+Space toggles this window; closing hides to the tray."
                .to_string(),
            x: 24.0,
            y: 696.0,
            width: 712.0,
            height: 24.0,
            size: 12.0,
            color: pal.muted,
        });

        self.hits = hits;
        for command in commands {
            let _ = engine_win::queue_command(launcher, command);
        }
    }
}

impl Supervisor {
    fn startup_path(&self) -> PathBuf {
        self.data_root.join("startup.json")
    }

    /// Persist settings; returns false (and sets status) on failure.
    fn persist_settings(&mut self) -> bool {
        match self.settings.save(&self.settings_path) {
            Ok(()) => true,
            Err(e) => {
                self.status = format!("settings save failed: {e}");
                false
            }
        }
    }

    /// Repaint the launcher title bar for the effective theme
    /// (DWM immersive dark mode follows theme / Windows).
    fn apply_launcher_titlebar_theme(&self) {
        if let Some(hwnd) = self.launcher.and_then(engine_win::hwnd_of) {
            let dark = self
                .settings
                .editor_effective_dark(windows_system_dark());
            apply_titlebar_theme(
                windows::Win32::Foundation::HWND(hwnd as *mut core::ffi::c_void),
                dark,
            );
        }
    }

    fn set_view(&mut self, view: ViewMode) {
        self.view = view;
        if view == ViewMode::Settings && self.settings_edit_hwnd != 0 {
            // Prefill with the stored override or the effective root.
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::SetWindowTextW;
            let text = self
                .settings
                .data_dir_override
                .clone()
                .unwrap_or_else(|| self.data_root.to_string_lossy().into_owned());
            let wide_text = wide(&text);
            unsafe {
                let _ = SetWindowTextW(
                    HWND(self.settings_edit_hwnd as *mut core::ffi::c_void),
                    windows_core::PCWSTR(wide_text.as_ptr()),
                );
            }
        }
        self.dirty = true;
    }

    /// Show/hide the native EDIT children to match the current view
    /// (settings data-folder field vs launcher paste box). Called
    /// from draw() on the UI thread.
    fn sync_edit_visibility(&mut self) {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_SHOW};
        let want_settings = self.view == ViewMode::Settings;
        if self.settings_edit_hwnd != 0 && self.settings_edit_shown != want_settings {
            unsafe {
                let _ = ShowWindow(
                    HWND(self.settings_edit_hwnd as *mut core::ffi::c_void),
                    if want_settings { SW_SHOW } else { SW_HIDE },
                );
            }
            self.settings_edit_shown = want_settings;
        }
        let want_paste = !want_settings;
        if self.paste_hwnd != 0 && self.paste_edit_shown != want_paste {
            unsafe {
                let _ = ShowWindow(
                    HWND(self.paste_hwnd as *mut core::ffi::c_void),
                    if want_paste { SW_SHOW } else { SW_HIDE },
                );
            }
            self.paste_edit_shown = want_paste;
        }
    }

    fn toggle_startup(&mut self, entry: usize) {
        let Some(entry_data) = self.entries.get(entry).cloned() else {
            return;
        };
        let now_on = toggle_startup_name(&mut self.startup_names, &entry_data.name);
        if let Err(e) = save_startup_names(&self.startup_path(), &self.startup_names) {
            self.status = format!("could not save startup mark: {e}");
        } else {
            self.status = format!(
                "{} launch at startup {}",
                entry_data.name,
                if now_on { "on" } else { "off" }
            );
        }
        self.dirty = true;
    }

    fn set_autostart_toggle(&mut self) {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("fluidos.exe"));
        if self.settings.autostart {
            match clear_autostart() {
                Ok(()) => {
                    self.settings.autostart = false;
                    if self.persist_settings() {
                        self.status = "autostart off".to_string();
                    }
                }
                Err(e) => self.status = format!("autostart off failed: {e}"),
            }
        } else {
            match set_autostart(&exe) {
                Ok(()) => {
                    self.settings.autostart = true;
                    if self.persist_settings() {
                        self.status = "autostart on — FluidOS will start hidden in the tray at login".to_string();
                    }
                }
                Err(e) => self.status = format!("autostart on failed: {e}"),
            }
        }
        self.dirty = true;
    }

    /// Sample every running process whose sample is due (~2/s).
    fn sample_profiles(&mut self) -> bool {
        let mut changed = false;
        // Disk-quota sweep (30 s cadence): warn once per breach.
        // Enforcement itself is runtime-side (storage.set rejects
        // over-quota writes); the supervisor only observes.
        let disk_quotas: Vec<(String, u64)> = self
            .running
            .iter()
            .map(|r| {
                (
                    r.name.clone(),
                    effective_disk_mb(self.load_limits(&r.name).4, self.settings.disk_limit_mb)
                        * 1024
                        * 1024,
                )
            })
            .collect();
        for (i, running) in self.running.iter_mut().enumerate() {
            if running.last_profile.elapsed() >= Duration::from_millis(500) {
                sample_process_profile(running);
                changed = true;
            }
            if running.last_disk_check.elapsed() >= Duration::from_secs(30) {
                running.last_disk_check = Instant::now();
                let dir = self.data_root.join(sanitize_name(&running.name));
                let size = dir_size_bytes(&dir);
                let quota = disk_quotas.get(i).map(|q| q.1).unwrap_or(256 * 1024 * 1024);
                if size > quota && !running.disk_warned {
                    running.disk_warned = true;
                    tracing::warn!(experience = %running.name, size, quota, "data disk quota exceeded (runtime rejects over-quota storage writes)");
                } else if size <= quota {
                    running.disk_warned = false;
                }
            }
        }
        changed
    }

    /// Build and write a diagnostics bundle (no log tails, no user
    /// file contents). `only_name` restricts the running list.
    fn capture_diagnostics(&mut self, reason: &str, only_name: Option<&str>) {
        let (screen_w, screen_h) = unsafe {
            use windows::Win32::UI::WindowsAndMessaging::{
                GetSystemMetrics, SYSTEM_METRICS_INDEX,
            };
            (
                GetSystemMetrics(SYSTEM_METRICS_INDEX(0)),
                GetSystemMetrics(SYSTEM_METRICS_INDEX(1)),
            )
        };
        let experiences: Vec<serde_json::Value> = self
            .entries
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "name": entry.name,
                    "permissions": self.load_toggles(&entry.name),
                    "launch_at_startup": self.startup_names.iter().any(|n| n == &entry.name),
                })
            })
            .collect();
        let running: Vec<serde_json::Value> = self
            .running
            .iter()
            .filter(|r| only_name.map(|n| n == r.name).unwrap_or(true))
            .map(|r| {
                serde_json::json!({
                    "name": r.name,
                    "pid": r.proc.pid,
                    "sandboxed": r.sandboxed,
                    "heartbeat_age_ms": r.last_pong.elapsed().as_millis(),
                    "cpu_percent_of_one_core": r.cpu_percent,
                    "memory_working_bytes": r.mem_working_bytes,
                    "memory_private_bytes": r.mem_private_bytes,
                    "frame_ms": r.frame_ms,
                    "fps": r.fps,
                    "js_last_ms": r.js_last_ms,
                    "js_max_ms": r.js_max_ms,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "reason": reason,
            "timestamp": diagnostics::timestamp_string(),
            "app": {
                "version": env!("CARGO_PKG_VERSION"),
                "script_api": engine_script::SCRIPT_API_VERSION,
            },
            "settings": {
                "autostart": self.settings.autostart,
                "language": self.settings.language,
                "render_backend": self.settings.render_backend,
                "sandbox": self.settings.sandbox,
                "sandbox_fail_closed": self.settings.sandbox_fail_closed,
                "cpu_limit_x100": self.settings.cpu_limit,
                "disk_limit_mb": self.settings.disk_limit_mb,
                "editor": self.settings.editor,
                "data_dir_override_set": self.settings.data_dir_override.is_some(),
                "data_root": self.data_root.to_string_lossy(),
            },
            "system": {
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "cores": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
                "screen": [screen_w, screen_h],
            },
            "experiences": experiences,
            "running": running,
        });
        match diagnostics::write_diagnostics_bundle(&self.data_root, &payload) {
            Ok(path) => {
                tracing::info!(path = %path.display(), reason, "diagnostics captured");
                self.status = format!("diagnostics saved: {}", path.display());
            }
            Err(e) => {
                self.status = format!("diagnostics capture failed: {e}");
            }
        }
        self.dirty = true;
    }

    /// Separate log-tail export (supervisor + running/selected logs).
    fn export_entries_zip(&mut self, entries: &[ExpEntry], zip_name: &str, label: &str) {
        let zip_path = downloads_dir().join(zip_name);
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries {
            collect_exp_files(&self.data_root, entry, &mut files);
        }
        files.sort();
        match write_stored_zip(&zip_path, &files) {
            Ok(()) => self.status = format!("exported {label} to {}", zip_path.display()),
            Err(e) => self.status = format!("export failed: {e}"),
        }
        self.dirty = true;
    }

    fn export_exp_zip(&mut self) {
        let Some(selected) = self.selected else {
            self.status = "export: nothing selected".to_string();
            self.dirty = true;
            return;
        };
        let Some(entry) = self.entries.get(selected).cloned() else {
            self.status = "export: nothing selected".to_string();
            self.dirty = true;
            return;
        };
        let zip_name = format!("FluidOS-{}.zip", sanitize_name(&entry.name));
        self.export_entries_zip(std::slice::from_ref(&entry), &zip_name, &entry.name.clone());
    }

    fn export_all_zip(&mut self) {
        let entries = self.entries.clone();
        let count = entries.len();
        self.export_entries_zip(
            &entries,
            "FluidOS-all.zip",
            &format!("all {count} experiences"),
        );
    }

    fn export_log_tail(&mut self) {
        let mut sections: Vec<(String, String)> = Vec::new();
        let sup_log = std::fs::read_to_string(self.data_root.join("supervisor.log"))
            .unwrap_or_default();
        sections.push((
            "supervisor.log".to_string(),
            diagnostics::tail_lines(&sup_log, 300),
        ));
        let mut names: Vec<String> = self.running.iter().map(|r| r.name.clone()).collect();
        if let Some(selected) = self.selected {
            if let Some(entry) = self.entries.get(selected) {
                if !names.contains(&entry.name) {
                    names.push(entry.name.clone());
                }
            }
        }
        for name in names {
            let path = self
                .data_root
                .join(sanitize_name(&name))
                .join("supervisor.log");
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            sections.push((
                format!("{name}/supervisor.log"),
                diagnostics::tail_lines(&content, 200),
            ));
        }
        match diagnostics::write_log_tail(&self.data_root, &sections) {
            Ok(path) => self.status = format!("log tail saved: {}", path.display()),
            Err(e) => self.status = format!("log tail export failed: {e}"),
        }
        self.dirty = true;
    }

    fn chip(
        pal: CanvasPalette,
        commands: &mut Vec<DrawCommand>,
        hits: &mut Vec<Hit>,
        x: f32,
        y: f32,
        w: f32,
        label: &str,
        value: &str,
        on: bool,
        action: HitAction,
    ) {
        let slate = pal.slate;
        // Pill width scales with the row width so half-width rows
        // (Sandbox + Fail-closed side by side) still get a sane pill
        // instead of a negative one past the row's right edge.
        let chip_w = (w * 0.34).clamp(84.0, 320.0);
        let chip_x = x + w - chip_w;
        commands.push(DrawCommand::Text {
            content: label.to_string(),
            x,
            y: y + 5.0,
            width: chip_x - x - 10.0,
            height: 20.0,
            size: 13.0,
            color: pal.text,
        });
        commands.push(DrawCommand::FillRoundedRectangle {
            x: chip_x,
            y,
            width: chip_w,
            height: 28.0,
            radius: 8.0,
            color: if on { pal.teal } else { slate },
        });
        commands.push(DrawCommand::Text {
            content: value.to_string(),
            x: chip_x + 12.0,
            y: y + 5.0,
            width: chip_w - 16.0,
            height: 20.0,
            size: 13.0,
            color: if on { pal.dark_text } else { pal.text },
        });
        hits.push(Hit {
            entry: usize::MAX,
            action,
            x: chip_x,
            y,
            w: chip_w,
            h: 28.0,
        });
    }

    fn push_text(
        commands: &mut Vec<DrawCommand>,
        content: String,
        x: f32,
        y: f32,
        w: f32,
        size: f32,
        color: Color,
    ) {
        commands.push(DrawCommand::Text {
            content,
            x,
            y,
            width: w,
            height: 22.0,
            size,
            color,
        });
    }

    /// Settings view body (drawn in place of rows/permissions/paste).
    fn draw_settings(&mut self, commands: &mut Vec<DrawCommand>, hits: &mut Vec<Hit>) {
        let pal = launcher_palette(self.settings.editor_effective_dark(windows_system_dark()));
        let slate = pal.slate;
        Self::push_text(commands, ui_string("settings.title", "en").to_string(), 24.0, 108.0, 400.0, 18.0, pal.text);
        // Back button.
        commands.push(DrawCommand::FillRoundedRectangle {
            x: 640.0, y: 104.0, width: 92.0, height: 30.0, radius: 8.0, color: slate,
        });
        Self::push_text(commands, ui_string("settings.back", "en").to_string(), 678.0, 110.0, 60.0, 13.0, pal.text);
        hits.push(Hit { entry: usize::MAX, action: HitAction::CloseSettings, x: 640.0, y: 104.0, w: 92.0, h: 30.0 });

        Self::push_text(commands, 
            format!("{} — current: {}", ui_string("settings.data_dir", "en"), self.data_root.display()),
            24.0, 146.0, 712.0, 13.0, pal.muted,
        );
        // Native EDIT (data folder) sits at (24,172,600x24); Save beside it.
        commands.push(DrawCommand::FillRoundedRectangle {
            x: 632.0, y: 172.0, width: 100.0, height: 24.0, radius: 8.0, color: pal.orange,
        });
        Self::push_text(commands, ui_string("settings.save", "en").to_string(), 642.0, 176.0, 90.0, 13.0, pal.dark_text);
        hits.push(Hit { entry: usize::MAX, action: HitAction::SaveSettings, x: 632.0, y: 172.0, w: 100.0, h: 24.0 });

        // Settings rows are one scrollable list (33 px pitch, same
        // pattern as the experience list): rows outside the visible
        // band are skipped, never drawn over the buttons below, so
        // adding a row can never stack onto them.
        let lang_value = if self.settings.language == "auto" {
            ui_string("settings.language.auto", "en")
        } else {
            ui_string("settings.language.en", "en")
        };
        let theme_value = match self.settings.theme_mode() {
            "dark" => ui_string("settings.theme.dark", "en").to_string(),
            "light" => ui_string("settings.theme.light", "en").to_string(),
            _ => format!(
                "{} — Windows {}",
                ui_string("settings.theme.system", "en"),
                if windows_system_dark() { "dark" } else { "light" }
            ),
        };
        let rows: Vec<(String, String, bool, HitAction, f32, f32)> = vec![
            (
                ui_string("settings.autostart", "en").to_string(),
                if self.settings.autostart { "ON" } else { "OFF" }.to_string(),
                self.settings.autostart,
                HitAction::ToggleAutostart,
                24.0,
                672.0,
            ),
            (
                ui_string("settings.language", "en").to_string(),
                lang_value.to_string(),
                self.settings.language != "auto",
                HitAction::CycleLanguage,
                24.0,
                672.0,
            ),
            (
                ui_string("settings.render", "en").to_string(),
                if self.settings.wants_dcomp() {
                    ui_string("settings.render.dcomp", "en")
                } else {
                    ui_string("settings.render.hwnd", "en")
                }
                .to_string(),
                self.settings.wants_dcomp(),
                HitAction::CycleRender,
                24.0,
                672.0,
            ),
            (
                ui_string("settings.sandbox", "en").to_string(),
                if self.settings.wants_restricted_sandbox() {
                    ui_string("settings.sandbox.restricted", "en")
                } else {
                    ui_string("settings.sandbox.job", "en")
                }
                .to_string(),
                self.settings.wants_restricted_sandbox(),
                HitAction::CycleSandbox,
                24.0,
                332.0,
            ),
            (
                ui_string("settings.fail_closed", "en").to_string(),
                if self.settings.sandbox_fail_closed { "ON" } else { "OFF" }.to_string(),
                self.settings.sandbox_fail_closed,
                HitAction::ToggleFailClosed,
                364.0,
                332.0,
            ),
            (
                ui_string("settings.editor", "en").to_string(),
                if self.settings.wants_webview2_editor() {
                    ui_string("settings.editor.webview2", "en")
                } else {
                    ui_string("settings.editor.richedit", "en")
                }
                .to_string(),
                self.settings.wants_webview2_editor(),
                HitAction::CycleEditor,
                24.0,
                672.0,
            ),
            (
                ui_string("settings.theme", "en").to_string(),
                theme_value.clone(),
                self.settings.theme_mode() != "light",
                HitAction::CycleTheme,
                24.0,
                672.0,
            ),
            (
                ui_string("settings.fetch_cap", "en").to_string(),
                fmt_mb(self.settings.fetch_mb),
                true,
                HitAction::CycleFetchCap,
                24.0,
                672.0,
            ),
            (
                ui_string("settings.download_cap", "en").to_string(),
                fmt_mb(self.settings.download_mb),
                true,
                HitAction::CycleDownloadCap,
                24.0,
                672.0,
            ),
            (
                ui_string("settings.stream_cap", "en").to_string(),
                fmt_mb(self.settings.stream_mb),
                true,
                HitAction::CycleStreamCap,
                24.0,
                672.0,
            ),
            (
                ui_string("settings.cpu_cap", "en").to_string(),
                fmt_cores(self.settings.cpu_limit),
                true,
                HitAction::CycleCpuCap,
                24.0,
                672.0,
            ),
            (
                ui_string("settings.disk_cap", "en").to_string(),
                fmt_mb(self.settings.disk_limit_mb),
                true,
                HitAction::CycleDiskCap,
                24.0,
                672.0,
            ),
        ];
        let max_settings_scroll = rows.len().saturating_sub(1);
        if self.settings_scroll > max_settings_scroll {
            self.settings_scroll = max_settings_scroll;
        }
        for (i, (label, value, on, action, x, w)) in rows.iter().enumerate() {
            let visible = i as i32 - self.settings_scroll as i32;
            if !(0..=10).contains(&visible) {
                continue;
            }
            let y = 246.0 + visible as f32 * 33.0;
            Self::chip(pal, commands, hits, *x, y, *w, label, value, *on, *action);
        }
        // Scroll gutter (rows end at x=696; buttons sit clear of them).
        for (label, y, action) in [
            ("▲", 246.0, HitAction::SettingsScrollUp),
            ("▼", 282.0, HitAction::SettingsScrollDown),
        ] {
            commands.push(DrawCommand::FillRoundedRectangle {
                x: 704.0,
                y,
                width: 32.0,
                height: 28.0,
                radius: 8.0,
                color: slate,
            });
            commands.push(DrawCommand::Text {
                content: label.to_string(),
                x: 713.0,
                y: y + 5.0,
                width: 14.0,
                height: 18.0,
                size: 12.0,
                color: pal.text,
            });
            hits.push(Hit { entry: usize::MAX, action, x: 704.0, y, w: 32.0, h: 28.0 });
        }

        for (label, x, action) in [
            (ui_string("settings.diagnostics", "en"), 24.0, HitAction::ExportDiagnostics),
            (ui_string("settings.log_tail", "en"), 256.0, HitAction::ExportLogTail),
        ] {
            commands.push(DrawCommand::FillRoundedRectangle {
                x, y: 616.0, width: 220.0, height: 28.0, radius: 8.0, color: slate,
            });
            Self::push_text(commands, label.to_string(), x + 12.0, 621.0, 200.0, 13.0, pal.text);
            hits.push(Hit { entry: usize::MAX, action, x, y: 616.0, w: 220.0, h: 28.0 });
        }

        Self::push_text(commands, ui_string("settings.restart_note", "en").to_string(), 24.0, 652.0, 712.0, 11.0, pal.muted);
        Self::push_text(commands, 
            format!("Settings file: {}", self.settings_path.display()),
            24.0, 674.0, 712.0, 11.0, pal.muted,
        );
    }
}

/// Sync state kept beside the Slint window (status-change detection for
/// the footer toaster, data-dir field overwrite guard while typing).
#[derive(Default)]
struct SlintSyncState {
    last_status: String,
    last_data_dir: Option<String>,
    last_exps: Vec<(String, i32, bool, String, String, String, i32, String)>,
    last_caps: Vec<(String, String, bool)>,
}

fn fmt_trim1(v: f64) -> String {
    let s = format!("{v:.1}");
    s.strip_suffix(".0").map(|x| x.to_string()).unwrap_or(s)
}

fn exp_initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "?".to_string())
}

/// Push Supervisor state into the Slint window's properties/models.
fn sync_slint_ui(ui: &LauncherWindow, state: &RefCell<SlintSyncState>) {
    SUPERVISOR.with(|cell| {
        let mut borrowed = cell.borrow_mut();
        let Some(sup) = borrowed.as_mut() else {
            return;
        };
        ui.global::<Palette>()
            .set_dark(sup.settings.editor_effective_dark(windows_system_dark()));
        let indices = sup.display_indices();
        let mut exps: Vec<Exp> = Vec::new();
        for idx in indices {
            let Some(entry) = sup.entries.get(idx).cloned() else {
                continue;
            };
            let running = sup.running_by_name(&entry.name);
            let (cpu_pct, mem_mb) = match running {
                Some(ri) => {
                    let r = &sup.running[ri];
                    (
                        (r.cpu_percent.round() as i32).clamp(0, 100),
                        (r.mem_working_bytes / 1_048_576) as i32,
                    )
                }
                None => (0, 0),
            };
            exps.push(Exp {
                name: entry.name.as_str().into(),
                idx: idx as i32,
                running: running.is_some(),
                state: if running.is_some() { "Running" } else { "Stopped" }.into(),
                cpu_t: if running.is_some() {
                    format!("{cpu_pct}% CPU").into()
                } else {
                    "".into()
                },
                mem_t: if running.is_some() {
                    format!("{mem_mb} MB").into()
                } else {
                    "".into()
                },
                cpu: cpu_pct,
                initial: exp_initial(&entry.name).into(),
            });
        }
        let exps_sig: Vec<(String, i32, bool, String, String, String, i32, String)> = exps
            .iter()
            .map(|e| {
                (
                    e.name.to_string(),
                    e.idx,
                    e.running,
                    e.state.to_string(),
                    e.cpu_t.to_string(),
                    e.mem_t.to_string(),
                    e.cpu,
                    e.initial.to_string(),
                )
            })
            .collect();
        if state.borrow().last_exps != exps_sig {
            ui.set_exps(slint::ModelRc::new(slint::VecModel::from(exps)));
            state.borrow_mut().last_exps = exps_sig;
        }
        ui.set_exp_count(sup.entries.len() as i32);
        let sel = sup
            .selected
            .filter(|&i| i < sup.entries.len());
        ui.set_selected(sel.map(|i| i as i32).unwrap_or(-1));
        ui.set_has_selection(sel.is_some());
        if let Some(sel_idx) = sel {
            let entry = sup.entries[sel_idx].clone();
            let toggles = sup.load_toggles(&entry.name);
            let limits = sup.load_limits(&entry.name);
            let requested = sup.requested_capabilities(&entry);
            let running = sup.running_by_name(&entry.name);
            ui.set_d_name(entry.name.as_str().into());
            ui.set_d_initial(exp_initial(&entry.name).into());
            ui.set_d_running(running.is_some());
            if let Some(ri) = running {
                let r = &sup.running[ri];
                ui.set_d_cpu_val(format!("{}", r.cpu_percent.round() as i64).into());
                ui.set_d_cpu_unit("% of 1 core".into());
                ui.set_d_mem_val(format!("{}", r.mem_working_bytes / 1_048_576).into());
                ui.set_d_mem_unit("MB".into());
                ui.set_d_frame_val(fmt_trim1(r.frame_ms).into());
                ui.set_d_js_val(fmt_trim1(r.js_last_ms).into());
            }
            ui.set_d_startup(sup.startup_names.iter().any(|n| n == &entry.name));
            ui.set_d_sandbox(effective_sandboxed(
                &toggles,
                sup.settings.wants_restricted_sandbox(),
            ));
            ui.set_d_write(toggles.iter().any(|g| g == "write"));
            ui.set_show_all(sup.show_all_caps);
            let mut caps: Vec<Cap> = Vec::new();
            for (id, label) in CAPABILITIES.iter() {
                let on = if *id == "headless" {
                    sup.headless_effective_host(&entry)
                } else {
                    toggles.iter().any(|g| g == id)
                };
                if sup.show_all_caps || on || *id == "headless" {
                    caps.push(Cap {
                        id: (*id).into(),
                        label: (*label).into(),
                        on,
                    });
                }
            }
            let _ = requested;
            let caps_sig: Vec<(String, String, bool)> = caps
                .iter()
                .map(|c| (c.id.to_string(), c.label.to_string(), c.on))
                .collect();
            if state.borrow().last_caps != caps_sig {
                ui.set_caps(slint::ModelRc::new(slint::VecModel::from(caps)));
                state.borrow_mut().last_caps = caps_sig;
            }
            ui.set_lim_fetch(fmt_mb(limits.0.unwrap_or(10)).into());
            ui.set_lim_download(fmt_mb(limits.1.unwrap_or(1024)).into());
            ui.set_lim_stream(fmt_mb(limits.2.unwrap_or(1024)).into());
            ui.set_lim_cpu(fmt_cores(limits.3.unwrap_or(200)).into());
            ui.set_lim_disk(fmt_mb(limits.4.unwrap_or(256)).into());
        }
        ui.set_set_autostart(sup.settings.autostart);
        ui.set_set_failclosed(sup.settings.sandbox_fail_closed);
        ui.set_set_language(
            if sup.settings.language == "auto" {
                "Automatic"
            } else {
                "English"
            }
            .into(),
        );
        ui.set_set_theme(
            match sup.settings.theme_mode() {
                "dark" => "Dark",
                "light" => "Light",
                _ => "System",
            }
            .into(),
        );
        ui.set_set_render(
            if sup.settings.wants_dcomp() {
                "DirectComposition"
            } else {
                "HWND"
            }
            .into(),
        );
        ui.set_set_sandboxmode(
            if sup.settings.wants_restricted_sandbox() {
                "Restricted token"
            } else {
                "Job limits only"
            }
            .into(),
        );
        ui.set_set_editor(
            if sup.settings.wants_webview2_editor() {
                "WebView2 + Monaco"
            } else {
                "RichEdit"
            }
            .into(),
        );
        ui.set_set_fetchcap(fmt_mb(sup.settings.fetch_mb).into());
        ui.set_set_downloadcap(fmt_mb(sup.settings.download_mb).into());
        ui.set_set_streamcap(fmt_mb(sup.settings.stream_mb).into());
        ui.set_set_cpucap(fmt_cores(sup.settings.cpu_limit).into());
        ui.set_set_diskcap(fmt_mb(sup.settings.disk_limit_mb).into());
        let dd = sup.settings.data_dir_override.clone().unwrap_or_default();
        {
            let mut st = state.borrow_mut();
            if st.last_data_dir.as_ref() != Some(&dd) {
                ui.set_data_dir(dd.clone().into());
                st.last_data_dir = Some(dd);
            }
            if st.last_status != sup.status {
                st.last_status = sup.status.clone();
                ui.set_status_text(sup.status.as_str().into());
                if !sup.status.is_empty() {
                    ui.set_status_shown(true);
                }
            }
        }
    });
}

#[cfg(windows)]
struct SlintTrayState {
    weak: slint::Weak<LauncherWindow>,
    visible: std::sync::atomic::AtomicBool,
}

#[cfg(windows)]
static SLINT_TRAY_STATE: std::sync::OnceLock<std::sync::Arc<SlintTrayState>> =
    std::sync::OnceLock::new();

#[cfg(windows)]
static SLINT_TRAY_INSTALLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
static SLINT_TRAY_HWND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Dedicated hidden top-level owner window for the tray icon and hotkey.
/// It is never hidden or destroyed when the Slint launcher hides to tray,
/// so Windows keeps the notification-area icon visible.
#[cfg(windows)]
fn create_slint_tray_window() -> Option<windows::Win32::Foundation::HWND> {
    use windows::Win32::Foundation::{HINSTANCE, HWND};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, RegisterClassW, WINDOW_EX_STYLE, WNDCLASSW, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_POPUP,
    };
    let existing = SLINT_TRAY_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if existing != 0 {
        return Some(HWND(existing as *mut core::ffi::c_void));
    }
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(windows_core::PCWSTR::null()).ok()?.0);
        let mut class = WNDCLASSW::default();
        class.lpfnWndProc = Some(slint_tray_wndproc);
        class.hInstance = instance;
        class.lpszClassName = windows_core::w!("FluidOSTrayWindow");
        let _ = RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0),
            windows_core::w!("FluidOSTrayWindow"),
            windows_core::PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            instance,
            None,
        )
        .ok()?;
        SLINT_TRAY_HWND.store(hwnd.0 as usize, std::sync::atomic::Ordering::SeqCst);
        Some(hwnd)
    }
}

#[cfg(windows)]
unsafe extern "system" fn slint_tray_wndproc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::{HWND, LRESULT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{DefWindowProcW, WM_HOTKEY};
    if msg == TRAY_CALLBACK_MSG {
        let mouse = (lparam.0 & 0xFFFF) as u32;
        if let Some(state) = SLINT_TRAY_STATE.get() {
            if mouse == 0x0205 {
                let visible = state.visible.load(std::sync::atomic::Ordering::SeqCst);
                match show_tray_menu(hwnd, visible) {
                    TRAY_MENU_OPEN => {
                        let state = state.clone();
                        let _ = slint::invoke_from_event_loop(move || slint_window_show(&state));
                    }
                    TRAY_MENU_EXIT => {
                        remove_tray_icon(hwnd);
                        SLINT_TRAY_INSTALLED.store(false, std::sync::atomic::Ordering::SeqCst);
                        let state = state.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            slint_window_hide(&state);
                            slint::quit_event_loop();
                        });
                    }
                    _ => {}
                }
            } else if mouse == 0x0202 {
                let state = state.clone();
                let _ = slint::invoke_from_event_loop(move || slint_window_toggle(&state));
            }
        }
        return LRESULT(0);
    }
    if msg == WM_HOTKEY {
        if let Some(state) = SLINT_TRAY_STATE.get() {
            let state = state.clone();
            let _ = slint::invoke_from_event_loop(move || slint_window_toggle(&state));
        }
        return LRESULT(0);
    }
    DefWindowProcW(HWND(hwnd.0), msg, WPARAM(wparam.0), lparam)
}

#[cfg(windows)]
fn reassert_slint_tray_icon() {
    let Some(hwnd) = create_slint_tray_window() else { return };
    remove_tray_icon(hwnd);
    let ok = add_tray_icon(hwnd);
    tracing::info!(hwnd = hwnd.0 as usize, ok, "slint tray: re-asserted icon");
}

#[cfg(windows)]
fn slint_window_show(state: &SlintTrayState) {
    if let Some(ui) = state.weak.upgrade() {
        let _ = ui.show();
        reassert_slint_tray_icon();
        state
            .visible
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if SLINT_LAUNCHER_HWND.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            install_slint_drop_target(&ui, ui.as_weak());
        }
        slint_apply_titlebar_theme(SUPERVISOR.with(|cell| {
            cell.borrow()
                .as_ref()
                .map(|sup| sup.settings.editor_effective_dark(windows_system_dark()))
                .unwrap_or(true)
        }));
    }
}

#[cfg(windows)]
fn slint_window_hide(state: &SlintTrayState) {
    if let Some(ui) = state.weak.upgrade() {
        ui.hide();
        reassert_slint_tray_icon();
        let was_visible = state
            .visible
            .swap(false, std::sync::atomic::Ordering::SeqCst);
        if was_visible {
            ui.set_status_text("FluidOS hidden — tray icon or Ctrl+Alt+Space to reopen".into());
            ui.set_status_shown(true);
        }
    }
}

#[cfg(windows)]
fn slint_window_toggle(state: &SlintTrayState) {
    if state.visible.load(std::sync::atomic::Ordering::SeqCst) {
        slint_window_hide(state);
    } else {
        slint_window_show(state);
    }
}

/// Attach the tray icon and Ctrl+Alt+Space to a dedicated hidden owner window
/// on the main thread, so hiding the Slint launcher never drops the icon.
#[cfg(windows)]
fn install_slint_tray(ui: &LauncherWindow, state: std::sync::Arc<SlintTrayState>) {
    use std::sync::atomic::Ordering;
    use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, HOT_KEY_MODIFIERS};

    let _ = SLINT_TRAY_STATE.set(state);
    if SLINT_TRAY_INSTALLED.load(Ordering::SeqCst) {
        return;
    }
    let Some(hwnd) = create_slint_tray_window() else {
        tracing::warn!("slint tray: failed to create tray owner window");
        return;
    };
    install_slint_drop_target(ui, ui.as_weak());
    let icon_ok = add_tray_icon(hwnd);
    let hotkey_ok = unsafe {
        RegisterHotKey(hwnd, 100, HOT_KEY_MODIFIERS(0x0001 | 0x0002), 0x20).is_ok()
    };
    if !icon_ok || !hotkey_ok {
        tracing::warn!(icon_ok, hotkey_ok, "slint tray: setup incomplete");
    } else {
        tracing::info!("slint tray: icon and Ctrl+Alt+Space registered");
    }
    // Only latch once the icon is actually installed, so the 100ms timer
    // retries if Explorer wasn't ready or a ghost icon blocked NIM_ADD.
    SLINT_TRAY_INSTALLED.store(icon_ok, Ordering::SeqCst);
}

/// Build 4 Slint launcher path: same thread-local Supervisor, Slint owns
/// presentation, a 100 ms timer drives on_tick + state sync. Tray icon,
/// global hotkey and close-to-tray are wired on the real Slint HWND.
/// Native OS file drop support for the Slint/winit window.
/// Slint's winit backend (v1.19.1) does not wire Explorer drops into
/// `DropArea`, so subclass the HWND and handle WM_DROPFILES directly.
#[cfg(windows)]
type WinProcFn = unsafe extern "system" fn(
    windows::Win32::Foundation::HWND,
    u32,
    windows::Win32::Foundation::WPARAM,
    windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT;

#[cfg(windows)]
static SLINT_DROP_WEAK: Mutex<Option<slint::Weak<LauncherWindow>>> = Mutex::new(None);
#[cfg(windows)]
static SLINT_PREV_WNDPROC: Mutex<Option<WinProcFn>> = Mutex::new(None);
#[cfg(windows)]
static SLINT_DROP_INSTALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(windows)]
static SLINT_LAUNCHER_HWND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(windows)]
fn slint_apply_titlebar_theme(dark: bool) {
    let hwnd = SLINT_LAUNCHER_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if hwnd != 0 {
        apply_titlebar_theme(
            windows::Win32::Foundation::HWND(hwnd as *mut core::ffi::c_void),
            dark,
        );
    }
}

#[cfg(windows)]
fn slint_handle_app_message(code: u32) {
    SUPERVISOR.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(sup) = guard.as_mut() else { return };
        if code == APP_CODE_EDITOR_RUN {
            if let Some(path) = PENDING_EDITOR_RUN.lock().ok().and_then(|mut g| g.take()) {
                let name = experience_name(&path);
                if sup.running_by_name(&name).is_some() {
                    sup.stop(&name);
                }
                sup.launch(path);
            }
        } else if code == APP_CODE_EDITOR_CLOSED {
            if let Some(path) = PENDING_EDITOR_CLOSED.lock().ok().and_then(|mut g| g.take()) {
                sup.open_editors.retain(|p| p != &path);
            }
        } else if code == APP_CODE_THEME {
            if let Some(mode) = PENDING_THEME.lock().ok().and_then(|mut g| g.take()) {
                sup.settings.theme = mode;
                if sup.persist_settings() {
                    sup.status = format!(
                        "theme: {} (applied live to the open editor)",
                        sup.settings.theme
                    );
                }
                sup.theme_dirty = true;
                push_theme_to_editors(sup.settings.theme_mode());
            }
        }
    });
}

#[cfg(windows)]
unsafe extern "system" fn slint_drop_wndproc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Shell::{DragFinish, DragQueryFileW, HDROP};
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, DefWindowProcW, WM_DROPFILES, WM_HOTKEY, WM_SETTINGCHANGE,
    };
    if msg == engine_win::APP_MESSAGE {
        let code = wparam.0 as u32;
        let weak = SLINT_DROP_WEAK.lock().ok().and_then(|g| g.clone());
        let _ = slint::invoke_from_event_loop(move || {
            slint_handle_app_message(code);
            if let Some(ui) = weak.and_then(|w| w.upgrade()) {
                sync_slint_ui(&ui, &RefCell::new(SlintSyncState::default()));
            }
        });
        return LRESULT(0);
    }
    if msg == WM_DROPFILES {
        let hdrop = HDROP(lparam.0 as *mut std::ffi::c_void);
        let len = DragQueryFileW(hdrop, 0, None) as usize;
        let mut buf = vec![0u16; len + 1];
        DragQueryFileW(hdrop, 0, Some(&mut buf));
        DragFinish(hdrop);
        let path = String::from_utf16_lossy(&buf[..len]);
        if !path.is_empty() {
            let weak = SLINT_DROP_WEAK.lock().ok().and_then(|g| g.clone());
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.and_then(|w| w.upgrade()) else { return };
                SUPERVISOR.with(|cell| {
                    if let Some(sup) = cell.borrow_mut().as_mut() {
                        sup.install_and_launch(PathBuf::from(&path));
                    }
                });
                sync_slint_ui(&ui, &RefCell::new(SlintSyncState::default()));
            });
        }
        return LRESULT(0);
    }
    if msg == WM_SETTINGCHANGE {
        // Windows light/dark toggled: System mode follows live (same as canvas).
        let _ = slint::invoke_from_event_loop(|| {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    if sup.settings.theme_mode() == "system" {
                        sup.theme_dirty = true;
                        sup.dirty = true;
                    }
                }
            });
        });
        return LRESULT(0);
    }
    if msg == TRAY_CALLBACK_MSG {
        let mouse = (lparam.0 & 0xFFFF) as u32;
        if let Some(state) = SLINT_TRAY_STATE.get() {
            if mouse == 0x0205 {
                // WM_RBUTTONUP: context menu (Open / Exit), same as canvas.
                let visible = state.visible.load(std::sync::atomic::Ordering::SeqCst);
                match show_tray_menu(hwnd, visible) {
                    TRAY_MENU_OPEN => {
                        let state = state.clone();
                        let _ = slint::invoke_from_event_loop(move || slint_window_show(&state));
                    }
                    TRAY_MENU_EXIT => {
                        remove_tray_icon(hwnd);
                        SLINT_TRAY_INSTALLED.store(false, std::sync::atomic::Ordering::SeqCst);
                        let state = state.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            slint_window_hide(&state);
                            slint::quit_event_loop();
                        });
                    }
                    _ => {}
                }
            } else if mouse == 0x0202 {
                // WM_LBUTTONUP: toggle launcher visibility.
                let state = state.clone();
                let _ = slint::invoke_from_event_loop(move || slint_window_toggle(&state));
            }
        }
        return LRESULT(0);
    }
    if msg == WM_HOTKEY {
        if let Some(state) = SLINT_TRAY_STATE.get() {
            let state = state.clone();
            let _ = slint::invoke_from_event_loop(move || slint_window_toggle(&state));
        }
        return LRESULT(0);
    }
    if msg == windows::Win32::UI::WindowsAndMessaging::WM_CLOSE {
        // Close X hides to tray directly in the WndProc: never forward to
        // winit/DefWindowProcW, which would destroy the window and exit.
        if let Some(state) = SLINT_TRAY_STATE.get() {
            let state = state.clone();
            let _ = slint::invoke_from_event_loop(move || {
                tracing::info!("tray close: hiding launcher to tray");
                slint_window_hide(&state);
            });
        }
        return LRESULT(0);
    }
    let prev = SLINT_PREV_WNDPROC.lock().ok().and_then(|g| *g);
    if let Some(prev_proc) = prev {
        CallWindowProcW(Some(prev_proc), HWND(hwnd.0), msg, WPARAM(wparam.0), LPARAM(lparam.0))
    } else {
        DefWindowProcW(HWND(hwnd.0), msg, WPARAM(wparam.0), LPARAM(lparam.0))
    }
}

#[cfg(windows)]
fn install_slint_drop_target(ui: &LauncherWindow, weak: slint::Weak<LauncherWindow>) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::winit_030::WinitWindowAccessor;
    use windows::Win32::Foundation::{BOOL, HWND};
    use windows::Win32::UI::Shell::DragAcceptFiles;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWLP_WNDPROC, SetWindowLongPtrW};
    let Some(Some(hwnd_val)) = ui.window().with_winit_window(|w| {
        let Ok(handle) = w.window_handle() else { return None };
        match handle.as_ref() {
            RawWindowHandle::Win32(win) => Some(win.hwnd.get()),
            _ => None,
        }
    }) else {
        tracing::debug!("slint drop target: winit window not ready yet");
        return;
    };
    if SLINT_DROP_INSTALLED.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let hwnd = HWND(hwnd_val as *mut std::ffi::c_void);
    SLINT_LAUNCHER_HWND.store(hwnd_val as usize, std::sync::atomic::Ordering::SeqCst);
    *SLINT_DROP_WEAK.lock().unwrap_or_else(|e| e.into_inner()) = Some(weak);
    unsafe {
        let prev = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
        if prev != 0 {
            *SLINT_PREV_WNDPROC.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(std::mem::transmute::<isize, WinProcFn>(prev));
        }
        SetWindowLongPtrW(hwnd, GWLP_WNDPROC, slint_drop_wndproc as isize);
        DragAcceptFiles(hwnd, BOOL(1));
    }
}

fn run_slint_launcher(autostart_hidden: bool) -> CoreResult<()> {
    let ui = LauncherWindow::new().map_err(|e| CoreError::Message(e.to_string()))?;
    let state = std::rc::Rc::new(RefCell::new(SlintSyncState::default()));
    let weak = ui.as_weak();

    // Close hides to the tray (Rust-side window API; the .slint Window
    // element has no close-requested callback).
    #[cfg(windows)]
    let slint_tray_state = std::sync::Arc::new(SlintTrayState {
        weak: weak.clone(),
        visible: std::sync::atomic::AtomicBool::new(!autostart_hidden),
    });
    #[cfg(windows)]
    {
        let tray_state = slint_tray_state.clone();
        ui.window().on_close_requested(move || {
            slint_window_hide(&tray_state);
            slint::CloseRequestResponse::HideWindow
        });
    }

    {
        let weak = weak.clone();
        let state = state.clone();
        let state = state.clone();
        ui.on_select_exp(move |idx: i32| {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    if idx >= 0 && (idx as usize) < sup.entries.len() {
                        sup.selected = Some(idx as usize);
                        sup.delete_armed = None;
                        sup.ensure_selected_visible();
                        sup.dirty = true;
                    }
                }
            });
            sync_with(&weak, &state);
            let _ = &state;
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_quick_toggle(move |idx: i32| {
            if idx >= 0 {
                SUPERVISOR.with(|cell| {
                    if let Some(sup) = cell.borrow_mut().as_mut() {
                        sup.toggle_entry(idx as usize);
                    }
                });
            }
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_toggle_detail(move || {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    if let Some(sel) = sup.selected {
                        sup.toggle_entry(sel);
                    }
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_edit_exp(move || {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    if let Some(sel) = sup.selected {
                        if let Some(entry_data) = sup.entries.get(sel).cloned() {
                            if entry_data.path.is_dir() {
                                sup.open_editor(entry_data.path.clone());
                            } else {
                                sup.status = "editor works on experience folders; this is a single .js file".to_string();
                                sup.dirty = true;
                            }
                        }
                    }
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_toggle_startup(move || {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    if let Some(sel) = sup.selected {
                        sup.toggle_startup(sel);
                    }
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_toggle_sandbox(move || {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    if let Some(sel) = sup.selected {
                        sup.toggle_sandbox(sel);
                    }
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_toggle_write(move || {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    if let Some(sel) = sup.selected {
                        sup.toggle_write(sel);
                    }
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_toggle_cap(move |id: slint::SharedString| {
            let id = id.to_string();
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    if let Some(sel) = sup.selected {
                        if let Some(pos) = CAPABILITIES.iter().position(|(cap, _)| *cap == id) {
                            sup.toggle_permission(sel, pos);
                        }
                    }
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_toggle_show_all(move || {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    sup.show_all_caps = !sup.show_all_caps;
                    sup.dirty = true;
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_lim_cycle(move |kind: i32| {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    if let Some(sel) = sup.selected {
                        sup.cycle_exp_limit(sel, kind.clamp(0, 4) as u8);
                    }
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_arm_delete(move || {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    if let Some(idx) = sup.selected {
                        if let Some(entry) = sup.entries.get(idx) {
                            sup.status = format!("Click delete again to permanently remove {}", entry.name);
                            sup.dirty = true;
                        }
                    }
                }
            });
            sync_with(&weak, &state);
        });
    }
        ui.on_delete_exp(move || {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    sup.delete_selected();
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_refresh(move || {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    sup.entries = scan_entries(&sup.experiences_dir);
                    if let Some(selected) = sup.selected {
                        if selected >= sup.entries.len() {
                            sup.selected = None;
                        }
                    }
                    sup.scroll = 0;
                    sup.delete_armed = None;
                    sup.status = format!("found {} experience(s)", sup.entries.len());
                    sup.dirty = true;
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_new_exp(move || {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    sup.create_experience();
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_paste_run(move || {
            paste_slint_text(&weak, false);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_paste_save(move || {
            paste_slint_text(&weak, true);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_install_pick(move || {
            if let Some(path) = rfd::FileDialog::new().pick_file() {
                SUPERVISOR.with(|cell| {
                    if let Some(sup) = cell.borrow_mut().as_mut() {
                        sup.install_and_launch(path);
                    }
                });
            }
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_search_changed(move |text: slint::SharedString| {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    sup.query = text.to_string();
                    sup.scroll = 0;
                    sup.dirty = true;
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_set_cycle(move |key: slint::SharedString| {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    match key.as_str() {
                        "language" => {
                            sup.settings.language = if sup.settings.language == "auto" {
                                "en".to_string()
                            } else {
                                "auto".to_string()
                            };
                            let effective = resolve_language(
                                &sup.settings.language,
                                unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() },
                            );
                            if sup.persist_settings() {
                                sup.status = format!(
                                    "language: {} (effective: {effective}; English only today)",
                                    sup.settings.language
                                );
                            }
                        }
                        "render" => {
                            sup.settings.render_backend = if sup.settings.wants_dcomp() {
                                "hwnd".to_string()
                            } else {
                                "dcomp".to_string()
                            };
                            if sup.persist_settings() {
                                sup.status = format!(
                                    "render backend: {} (applies to experiences launched afterwards)",
                                    sup.settings.render_backend
                                );
                            }
                        }
                        "sandbox_mode" => {
                            sup.settings.sandbox = if sup.settings.wants_restricted_sandbox() {
                                "job".to_string()
                            } else {
                                "restricted".to_string()
                            };
                            if sup.persist_settings() {
                                sup.status = format!(
                                    "sandbox: {} (applies to experiences launched afterwards)",
                                    sup.settings.sandbox
                                );
                            }
                        }
                        "editor" => {
                            sup.settings.editor = if sup.settings.wants_webview2_editor() {
                                "richedit".to_string()
                            } else {
                                "webview2".to_string()
                            };
                            if sup.persist_settings() {
                                sup.status = format!(
                                    "editor: {} (applies to editors opened afterwards)",
                                    sup.settings.editor
                                );
                            }
                        }
                        "theme" => {
                            sup.settings.theme = match sup.settings.theme_mode() {
                                "dark" => "light".to_string(),
                                "light" => "system".to_string(),
                                _ => "dark".to_string(),
                            };
                            if sup.persist_settings() {
                                sup.status = format!(
                                    "theme: {} (applied live to open editors)",
                                    sup.settings.theme
                                );
                            }
                            push_theme_to_editors(sup.settings.theme_mode());
                            sup.theme_dirty = true;
                        }
                        "fetch" => {
                            sup.settings.fetch_mb = next_ladder(sup.settings.fetch_mb, &FETCH_MB_LADDER);
                            if sup.persist_settings() {
                                sup.status = format!(
                                    "max fetch (memory): {} (per-experience caps clamp to this)",
                                    fmt_mb(sup.settings.fetch_mb)
                                );
                            }
                        }
                        "download" => {
                            sup.settings.download_mb =
                                next_ladder(sup.settings.download_mb, &DOWNLOAD_MB_LADDER);
                            if sup.persist_settings() {
                                sup.status = format!(
                                    "max download (disk): {} (per-experience caps clamp to this)",
                                    fmt_mb(sup.settings.download_mb)
                                );
                            }
                        }
                        "stream" => {
                            sup.settings.stream_mb =
                                next_ladder(sup.settings.stream_mb, &DOWNLOAD_MB_LADDER);
                            if sup.persist_settings() {
                                sup.status = format!(
                                    "max stream total: {} (per-experience caps clamp to this)",
                                    fmt_mb(sup.settings.stream_mb)
                                );
                            }
                        }
                        "cpu" => {
                            sup.settings.cpu_limit = next_ladder(sup.settings.cpu_limit, &CPU_X100_LADDER);
                            if sup.persist_settings() {
                                sup.status = format!(
                                    "max CPU per experience: {} (per-experience caps clamp to this)",
                                    fmt_cores(sup.settings.cpu_limit)
                                );
                            }
                        }
                        "disk" => {
                            sup.settings.disk_limit_mb =
                                next_ladder(sup.settings.disk_limit_mb, &DISK_MB_LADDER);
                            if sup.persist_settings() {
                                sup.status = format!(
                                    "max disk data per experience: {} (per-experience caps clamp to this)",
                                    fmt_mb(sup.settings.disk_limit_mb)
                                );
                            }
                        }
                        _ => {}
                    }
                    sup.dirty = true;
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_set_toggle(move |key: slint::SharedString| {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    match key.as_str() {
                        "autostart" => sup.set_autostart_toggle(),
                        "failclosed" => {
                            sup.settings.sandbox_fail_closed = !sup.settings.sandbox_fail_closed;
                            if sup.persist_settings() {
                                sup.status = format!(
                                    "sandbox fail-closed: {} (failed sandbox spawns refuse to launch instead of falling back)",
                                    if sup.settings.sandbox_fail_closed { "ON" } else { "OFF" }
                                );
                            }
                            sup.dirty = true;
                        }
                        _ => {}
                    }
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        let state = state.clone();
        ui.on_save_data_dir(move || {
            let Some(ui) = weak.upgrade() else { return };
            let text = ui.get_data_dir().to_string().trim().to_string();
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    sup.settings.data_dir_override =
                        if text.is_empty() { None } else { Some(text.clone()) };
                    if sup.persist_settings() {
                        sup.status =
                            "settings saved — restart FluidOS to apply a changed data folder".to_string();
                    }
                    sup.dirty = true;
                }
            });
            state.borrow_mut().last_data_dir = None;
            sync_slint_ui(&ui, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_export_diag(move || {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    sup.capture_diagnostics("manual-export", None);
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_export_log(move || {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    sup.export_log_tail();
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_export_all(move || {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    sup.export_all_zip();
                }
            });
            sync_with(&weak, &state);
        });
    }
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_export_exp(move || {
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    sup.export_exp_zip();
                }
            });
            sync_with(&weak, &state);
        });
    }

    ui.on_can_drop_transfer(|transfer: slint::DataTransfer| transfer.has_file_paths());
    {
        let weak = weak.clone();
        let state = state.clone();
        ui.on_dropped_transfer(move |transfer: slint::DataTransfer| {
            let first_path = transfer
                .file_paths()
                .ok()
                .and_then(|mut paths| paths.next().map(|p| p.to_path_buf()));
            if let Some(path) = first_path {
                if path.exists() {
                    SUPERVISOR.with(|cell| {
                        if let Some(sup) = cell.borrow_mut().as_mut() {
                            sup.install_and_launch(path);
                        }
                    });
                }
            }
            sync_with(&weak, &state);
        });
    }

    sync_slint_ui(&ui, &state);

    // Launch exactly the experiences marked "Launch at startup".
    SUPERVISOR.with(|cell| {
        if let Some(sup) = cell.borrow_mut().as_mut() {
            let to_launch: Vec<PathBuf> = sup
                .entries
                .iter()
                .filter(|e| sup.startup_names.iter().any(|n| n == &e.name))
                .map(|e| e.path.clone())
                .collect();
            for path in to_launch {
                sup.launch(path);
            }
            if autostart_hidden {
                sup.status =
                    "started hidden (autostart) — tray icon or Ctrl+Alt+Space to open".to_string();
                sup.dirty = true;
            }
        }
    });
    sync_slint_ui(&ui, &state);

    let timer_weak = ui.as_weak();
    let timer_state = state.clone();
    let tray_state = slint_tray_state.clone();
    let timer = slint::Timer::default();
    let mut last_titlebar_dark: Option<bool> = None;
    let mut tray_retry_ticks: u32 = 0;
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
        let Some(ui) = timer_weak.upgrade() else { return };
        #[cfg(windows)]
        if SLINT_LAUNCHER_HWND.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            install_slint_drop_target(&ui, ui.as_weak());
        }
        #[cfg(windows)]
        if !SLINT_TRAY_INSTALLED.load(std::sync::atomic::Ordering::SeqCst) {
            tray_retry_ticks += 1;
            if tray_retry_ticks >= 10 {
                tray_retry_ticks = 0;
                install_slint_tray(&ui, tray_state.clone());
            }
        }
        #[cfg(windows)]
        let theme_dirty = SUPERVISOR.with(|cell| {
            if let Some(sup) = cell.borrow_mut().as_mut() {
                if sup.theme_dirty {
                    sup.theme_dirty = false;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        });
        SUPERVISOR.with(|cell| {
            if let Some(sup) = cell.borrow_mut().as_mut() {
                sup.query = ui.get_search_text().to_string();
                sup.on_tick();
            }
        });
        sync_slint_ui(&ui, &timer_state);
        #[cfg(windows)]
        {
            let dark = ui.global::<Palette>().get_dark();
            if (theme_dirty || last_titlebar_dark != Some(dark))
                && SLINT_LAUNCHER_HWND.load(std::sync::atomic::Ordering::SeqCst) != 0
            {
                last_titlebar_dark = Some(dark);
                slint::Timer::single_shot(Duration::from_millis(33), move || {
                    slint_apply_titlebar_theme(dark);
                });
            }
        }
    });

    tracing::info!("fluidos supervisor running (Slint launcher)");
    // Realize the native HWND at startup even in --autostart hidden mode so
    // drop, titlebar theme, and editor HWND bindings exist immediately.
    // show() + hide() without an event-loop turn creates the winit window hidden.
    ui.show().map_err(|e| CoreError::Message(e.to_string()))?;
    if autostart_hidden {
        ui.hide();
    }
    #[cfg(windows)]
    install_slint_tray(&ui, slint_tray_state.clone());
    slint::run_event_loop().map_err(|e| CoreError::Message(e.to_string()))?;
    drop(timer);

    // Stop all children so no orphan runtimes survive the supervisor.
    SUPERVISOR.with(|cell| {
        if let Some(sup) = cell.borrow_mut().as_mut() {
            let names: Vec<String> = sup.running.iter().map(|r| r.name.clone()).collect();
            for name in names {
                sup.stop(&name);
            }
        }
    });
    Ok(())
}

fn sync_with(weak: &slint::Weak<LauncherWindow>, state: &std::rc::Rc<RefCell<SlintSyncState>>) {
    if let Some(ui) = weak.upgrade() {
        sync_slint_ui(&ui, state);
    }
}

fn paste_slint_text(weak: &slint::Weak<LauncherWindow>, save_as: bool) {
    let Some(ui) = weak.upgrade() else { return };
    let text = ui.get_paste_text().to_string();
    SUPERVISOR.with(|cell| {
        if let Some(sup) = cell.borrow_mut().as_mut() {
            sup.paste_override = text;
            sup.run_pasted(save_as);
        }
    });
    // Sync with a scratch state (status text still refreshes via the timer).
    let scratch = RefCell::new(SlintSyncState::default());
    sync_slint_ui(&ui, &scratch);
}

fn run_supervisor(config: &EngineConfig, data_root: &Path, autostart_hidden: bool) -> CoreResult<()> {
    let base_dir = exe_dir();
    let experiences_dir = if config.experiences_dir.is_absolute() {
        config.experiences_dir.clone()
    } else {
        base_dir.join(&config.experiences_dir)
    };
    std::fs::create_dir_all(&experiences_dir).map_err(|e| {
        CoreError::Message(format!(
            "failed to create experiences dir {}: {e}",
            experiences_dir.display()
        ))
    })?;
    let _ = std::fs::create_dir_all(data_root);

    let (tx, rx) = channel::<ChildEvent>();
    let entries = scan_entries(&experiences_dir);
    let settings_path = AppSettings::path_next_to_exe();
    let settings = AppSettings::load_or_default(&settings_path);
    let startup_names = load_startup_names(&data_root.join("startup.json"));
    SUPERVISOR.with(|cell| {
        *cell.borrow_mut() = Some(Supervisor {
            experiences_dir: experiences_dir.clone(),
            exe_dir: base_dir.clone(),
            data_root: data_root.to_path_buf(),
            entries,
            running: Vec::new(),
            tx,
            rx,
            selected: None,
            launcher: None,
            launcher_visible: !autostart_hidden,
            tray_added: false,
            search_hwnd: 0,
            paste_hwnd: 0,
            query: String::new(),
            scroll: 0,
            panel_scroll: 0,
            panel_scroll_entry: usize::MAX,
            settings_scroll: 0,
            delete_armed: None,
            hits: Vec::new(),
            status: String::new(),
            dirty: true,
            theme_dirty: false,
            counter: 0,
            open_editors: Vec::new(),
            settings,
            settings_path,
            view: ViewMode::Launcher,
            settings_edit_hwnd: 0,
            settings_edit_shown: false,
            paste_edit_shown: true,
            paste_override: String::new(),
            startup_names,
            show_all_caps: false,
            scan_cache_path: PathBuf::new(),
            scan_cache_mtime: None,
            scan_cache_caps: Vec::new(),
            ix_pending: std::collections::HashMap::new(),
            ix_seq: 0,
        });
    });

    // Slint is the default launcher; FLUIDOS_UI=canvas opts back into the
    // legacy canvas presentation layer (same thread-local Supervisor).
    if slint_ui_requested() {
        return run_slint_launcher(autostart_hidden);
    }

    engine_win::set_event_handler(Some(Box::new(|ev: UiEvent| {
        SUPERVISOR.with(|cell| {
            if let Some(sup) = cell.borrow_mut().as_mut() {
                sup.on_event(ev);
            }
        });
    })));
    engine_win::set_tick_handler(Some(Box::new(|| {
        SUPERVISOR.with(|cell| {
            if let Some(sup) = cell.borrow_mut().as_mut() {
                sup.on_tick();
            }
        });
    })));
    engine_win::set_drop_script_handler(Some(Box::new(|path: PathBuf| {
        SUPERVISOR.with(|cell| {
            if let Some(sup) = cell.borrow_mut().as_mut() {
                sup.install_and_launch(path);
                if sup.dirty {
                    sup.draw();
                    sup.dirty = false;
                }
            }
        });
    })));

    let options = WindowOptions {
        title: "FluidOS".to_string(),
        x: 120,
        y: 80,
        width: 760,
        height: 740,
        visible: !autostart_hidden,
        ..WindowOptions::default()
    };
    let launcher = engine_win::create_window(&options, Vec::new())?;
    SUPERVISOR.with(|cell| {
        if let Some(sup) = cell.borrow_mut().as_mut() {
            sup.launcher = Some(launcher);
            sup.draw();
            sup.dirty = false;
        }
    });

    // Native EDIT children on the launcher (search box + paste-JS box).
    // The engine has no text-input widget, so these are plain child
    // controls polled on tick. Positions match draw(): search at
    // (84,52,300x24) beside the "Search" label; paste at (24,606,520x24).
    #[cfg(windows)]
    if let Some(launcher_hwnd) = engine_win::hwnd_of(launcher) {
        unsafe {
            use windows::Win32::Graphics::Gdi::CreateFontW;
            use windows::Win32::System::LibraryLoader::GetModuleHandleW;
            use windows::Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, SendMessageW, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE,
                SW_HIDE, WS_BORDER,
                WS_CHILD, WS_TABSTOP, WS_VSCROLL, WS_VISIBLE,
            };
            use windows::Win32::Foundation::{LPARAM, WPARAM};
            use windows_core::PCWSTR;
            let hinstance: windows::Win32::Foundation::HINSTANCE =
                GetModuleHandleW(None).map(|m| m.into()).unwrap_or_default();
            let font = CreateFontW(
                -16, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 4, 0, windows_core::w!("Segoe UI"),
            );
            const ES_AUTOHSCROLL: u32 = 0x0080;
            const ES_MULTILINE: u32 = 0x0004;
            let make_edit = |x: i32,
                             y: i32,
                             w: i32,
                             h: i32,
                             extra: u32|
             -> usize {
                let style = WS_CHILD
                    | WS_VISIBLE
                    | WS_BORDER
                    | WS_TABSTOP
                    | WINDOW_STYLE(ES_AUTOHSCROLL)
                    | WINDOW_STYLE(extra);
                match CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    windows_core::w!("EDIT"),
                    PCWSTR::null(),
                    style,
                    x,
                    y,
                    w,
                    h,
                    windows::Win32::Foundation::HWND(launcher_hwnd as *mut core::ffi::c_void),
                    None,
                    hinstance,
                    None,
                ) {
                    Ok(edit) => {
                        let _ = SendMessageW(
                            edit,
                            0x0030, // WM_SETFONT
                            WPARAM(font.0 as usize),
                            LPARAM(1),
                        );
                        edit.0 as usize
                    }
                    Err(_) => 0,
                }
            };
            let search_hwnd = make_edit(84, 52, 300, 24, 0);
            let paste_hwnd = make_edit(24, 606, 520, 24, ES_MULTILINE);
            let _ = paste_hwnd; // WS_VSCROLL unused: single-row paste box
            // Settings-view data-folder field (hidden until Settings opens).
            let settings_hwnd = make_edit(24, 172, 600, 24, ES_AUTOHSCROLL);
            if settings_hwnd != 0 {
                let _ = ShowWindow(
                    windows::Win32::Foundation::HWND(settings_hwnd as *mut core::ffi::c_void),
                    SW_HIDE,
                );
            }
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    sup.search_hwnd = search_hwnd;
                    sup.paste_hwnd = paste_hwnd;
                    sup.settings_edit_hwnd = settings_hwnd;
                    sup.apply_launcher_titlebar_theme();
                }
            });
            // Tray icon + global hotkey (Ctrl+Alt+Space) + close-to-tray veto.
            add_tray_icon(windows::Win32::Foundation::HWND(launcher_hwnd as *mut core::ffi::c_void));
            SUPERVISOR.with(|cell| {
                if let Some(sup) = cell.borrow_mut().as_mut() {
                    sup.tray_added = true;
                }
            });
        }
    }
    let _ = engine_win::register_hotkey(launcher, 100, 0x0003, 0x20); // MOD_CONTROL|MOD_ALT, VK_SPACE
    engine_win::set_close_veto_handler(Some(Box::new(|id| {
        SUPERVISOR.with(|cell| {
            cell.borrow_mut()
                .as_mut()
                .map(|sup| sup.on_launcher_close(id))
                .unwrap_or(false)
        })
    })));

    // Launch exactly the experiences explicitly marked "Launch at
    // startup" (recents never auto-launch). With --autostart the
    // launcher stays hidden in the tray.
    SUPERVISOR.with(|cell| {
        if let Some(sup) = cell.borrow_mut().as_mut() {
            let to_launch: Vec<PathBuf> = sup
                .entries
                .iter()
                .filter(|e| sup.startup_names.iter().any(|n| n == &e.name))
                .map(|e| e.path.clone())
                .collect();
            for path in to_launch {
                sup.launch(path);
            }
            if autostart_hidden {
                sup.status =
                    "started hidden (autostart) — tray icon or Ctrl+Alt+Space to open".to_string();
                sup.dirty = true;
            }
        }
    });

    tracing::info!("fluidos supervisor running (launcher open)");
    engine_win::run_message_loop()?;

    // Stop all children so no orphan runtimes survive the supervisor.
    SUPERVISOR.with(|cell| {
        if let Some(sup) = cell.borrow_mut().as_mut() {
            let names: Vec<String> = sup.running.iter().map(|r| r.name.clone()).collect();
            for name in names {
                sup.stop(&name);
            }
        }
    });
    tracing::info!("fluidos supervisor shut down");
    Ok(())
}

// ---------------------------------------------------------------------------
// Runtime mode (one experience per process)
// ---------------------------------------------------------------------------

/// Terminate this process immediately with code 0, bypassing atexit /
/// DLL-detach cleanup. Runtime threads call this on shutdown paths:
/// plain `process::exit` was observed to stall while the main thread
/// was also exiting after window close (heartbeat silence -> the
/// supervisor's 30s hang-kill), whereas TerminateProcess cannot hang.
fn exit_process_zero() -> ! {
    use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
    let _ = unsafe { TerminateProcess(GetCurrentProcess(), 0) };
    std::process::exit(0);
}

fn run_runtime(path: PathBuf, pipe_name: String, ipc_token: String) -> CoreResult<()> {
    use windows::Win32::Foundation::HANDLE;
    let name = experience_name(&path);
    // Two pipes, one per direction (never concurrent sync read+write
    // on one endpoint — that serializes and deadlocks, proven by
    // retest logs even across DuplicateHandle):
    //   up:   this process -> supervisor (HELLO/STATS/PONG)
    //   down: supervisor -> this process (STOP)
    let down_pipe_name = format!("{pipe_name}-down");
    let up_handle = connect_pipe_client(&pipe_name)
        .map(|usize_handle| HANDLE(usize_handle as *mut core::ffi::c_void));
    let down_handle = connect_pipe_client(&down_pipe_name)
        .map(|usize_handle| HANDLE(usize_handle as *mut core::ffi::c_void));
    match &up_handle {
        Some(_) => tracing::info!(experience = %name, "runtime pipe connected"),
        None => {
            tracing::warn!(experience = %name, pipe = %pipe_name, "runtime pipe CONNECT FAILED")
        }
    }
    if let Some(handle) = up_handle {
        let hello_ok = pipe_write(handle, format!("HELLO {name} {ipc_token}\n").as_bytes());
        tracing::info!(experience = %name, hello_ok, "runtime HELLO sent");
        // HANDLE (*mut c_void) is not Send, so threads capture raw
        // handles as usize and rebuild HANDLE inside (same pattern as
        // the supervisor's pipe reader).
        let up_usize = handle.0 as usize;
        // Inter-experience outgoing transport (supervisor-brokered).
        engine_script::set_ix_up_handle(up_usize);
        // Reader: supervisor commands on the down-pipe. EOF/errors mean
        // the supervisor is gone — exit rather than orphan.
        match down_handle {
            Some(down) => {
                let down_usize = down.0 as usize;
                let ix_name = name.clone();
                std::thread::spawn(move || {
                    let handle = HANDLE(down_usize as *mut core::ffi::c_void);
            let mut buffer = [0u8; 4096];
            let mut leftover = String::new();
            loop {
                let Some(read) = pipe_read_chunk(handle, &mut buffer) else {
                    exit_process_zero();
                };
                leftover.push_str(&String::from_utf8_lossy(&buffer[..read]));
                while let Some(pos) = leftover.find('\n') {
                    let line: String = leftover.drain(..=pos).collect();
                    let trimmed = line.trim();
                    if trimmed == "STOP" {
                        // Terminate first, no logging before it: if the
                        // main thread is mid-exit holding the stdout lock,
                        // a tracing call here would block and never exit.
                        exit_process_zero();
                    } else if let Some(rest) = trimmed.strip_prefix("IX ") {
                        tracing::debug!(experience = %ix_name, len = rest.len(), "inter-experience envelope received on down-pipe");
                        engine_script::push_ix_incoming(rest);
                    } else {
                        tracing::warn!(experience = %ix_name, line = %trimmed.chars().take(48).collect::<String>(), "down-pipe line NOT classified (expected STOP or IX)");
                    }
                }
            }
                });
            }
            None => {
                tracing::warn!(experience = %name, pipe = %down_pipe_name, "runtime command pipe CONNECT FAILED");
            }
        }
        std::thread::spawn(move || {
            let mut first = true;
            loop {
                std::thread::sleep(Duration::from_secs(3));
                // Backstop: last visible window closed -> exit even if
                // WM_QUIT never reached the message loop (observed
                // lingering windowless processes after window close).
                // Exception: a decided stay-alive (headless) keeps the
                // heartbeat (and process) going.
                if engine_win::quit_requested() {
                    let (decided, stay) = engine_script::lifecycle_outcome();
                    if decided && !stay {
                        // Terminate FIRST, no logging before it: when the
                        // main thread is stuck in exit cleanup it holds
                        // the stdout lock, so a tracing call here blocks
                        // forever and the backstop never fires (proven by
                        // retest: loop-exit logged, backstop never did).
                        exit_process_zero();
                    }
                }
                let heartbeat_handle = HANDLE(up_usize as *mut core::ffi::c_void);
                // Profiling: frame + JS dispatch timings ride along with
                // the heartbeat (supervisor parses STATS lines before PONG).
                let (js_last, js_max, _) = engine_script::js_stats();
                let frame = engine_win::frame_stats();
                let stats = format!(
                    "STATS {:.3} {:.2} {:.3} {:.3}\n",
                    frame.frame_ms, frame.fps, js_last, js_max
                );
                // Serialize with JS-thread IX writes: byte-type pipe
                // writes from two threads can interleave (MS docs:
                // byte pipes do not preserve write boundaries).
                let _up_guard = engine_script::lock_up_write();
                let stats_ok = pipe_write(heartbeat_handle, stats.as_bytes());
                let pong_ok = pipe_write(heartbeat_handle, b"PONG\n");
                if engine_script::stay_alive() {
                    let _ = pipe_write(heartbeat_handle, b"HEADLESS\n");
                }
                if first {
                    tracing::info!(stats_ok, pong_ok, "runtime first heartbeat writes");
                    first = false;
                }
                if !stats_ok || !pong_ok {
                    exit_process_zero();
                }
            }
        });
    }

    // The JS lifecycle tick decides stay-headless vs quit after the
    // last visible window closes; the platform loop must not quit on
    // its own in runtime mode.
    engine_win::set_quit_on_last_window_close(false);

    match engine_script::run_dropped(&path) {
        Ok(()) => tracing::info!(experience = %name, "runtime experience started"),
        Err(e) => {
            tracing::error!(experience = %name, error = %e, "runtime experience failed");
            // Brief pause so the piped log line flushes to the supervisor,
            // then exit instead of hanging on the hidden keep-alive window:
            // a failed script must not linger as a phantom "running" process.
            std::thread::sleep(Duration::from_millis(500));
            return Ok(());
        }
    }

    let hidden = WindowOptions {
        title: "FluidOS runtime".to_string(),
        x: -32000,
        y: -32000,
        width: 16,
        height: 16,
        visible: false,
        ..WindowOptions::default()
    };
    engine_win::run_app(&hidden, Vec::new())?;
    tracing::info!(experience = %name, "runtime message loop exited");
    Ok(())
}

// ---------------------------------------------------------------------------
// Built-in editor (native window on its own thread)
// ---------------------------------------------------------------------------

const IDC_FILELIST: i32 = 101;
const IDC_EDIT: i32 = 102;
const IDC_SAVE: i32 = 103;
const IDC_RUN: i32 = 104;
const IDC_CLOSE: i32 = 105;
const IDC_STATUS: i32 = 106;
const IDC_NAMEEDIT: i32 = 107;
const IDC_NEWFILE: i32 = 108;
const IDC_RENAMEFILE: i32 = 109;
const IDC_DELETEFILE: i32 = 110;
const IDC_CONSOLE: i32 = 111;
const IDC_LOADING: i32 = 112;
const IDC_LOADINGTEXT: i32 = 113;
const TRAY_CALLBACK_MSG: u32 = 0x8001;
const TRAY_ICON_ID: u32 = 77;

const NEW_EXPERIENCE_TEMPLATE: &str = "// New FluidOS experience.\n// Esc is a normal key event: this script decides to close on it.\nconst w = await Engine.createWindow({ title: \"My experience\", x: 120, y: 120, width: 520, height: 300 });\nw.clear(\"#14181d\");\nw.text(\"Hello from my experience\", 32, 40, 24, \"#ffffff\");\nw.onKeyDown((ev) => { if (ev.keyCode === 27) w.close(); });\nEngine.log(\"new experience running\");\n";

struct EditorState {
    root: PathBuf,
    files: Vec<PathBuf>, // relative paths
    current: Option<PathBuf>,
    dirty: bool,
    loading: bool,
    font: usize,
    brush_edit: usize,
    launcher_hwnd: usize,
    data_root: PathBuf,
    rich: bool,
    /// WebView2/Monaco surface when the web editor is active.
    web: Option<webedit::WebEditor>,
    /// Last console tail sent to the web page (dedupe timer sends).
    console_sent: String,
    /// Reentrancy guard for draining page messages (sends pump).
    draining: bool,
    /// Sidebar-black brush for the loading overlay fill.
    brush_sidebar: usize,
    /// Teal brush for the loading spinner ring.
    brush_spinner: usize,
    /// True from window creation until the web page signals ready
    /// (or the RichEdit fallback takes over).
    web_loading: bool,
    /// Spinner ring rotation angle in degrees.
    loading_angle: u32,
    /// Normalized theme mode: system | dark | light.
    theme_mode: String,
    /// Effective theme (after resolving "system" against Windows).
    dark: bool,
    /// Last LAUNCHER_THEME_PUSH sequence this editor applied.
    theme_push_seen: u64,
}

fn collect_files(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, root: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > 3 {
            return;
        }
        if let Ok(read) = std::fs::read_dir(dir) {
            for entry in read.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, root, depth + 1, out);
                } else if let Ok(rel) = path.strip_prefix(root) {
                    out.push(rel.to_path_buf());
                }
            }
        }
    }
    let mut files = Vec::new();
    walk(root, root, 0, &mut files);
    files.sort();
    files
}

fn is_binary_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "ico" | "exe" | "dll" | "zip" | "wasm" | "bmp" | "ttf"
            | "otf" | "woff" | "woff2"
    )
}

fn editor_thread(root: PathBuf, launcher_hwnd: usize, data_root: PathBuf, prefer_web: bool) {
    unsafe {
        use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
        use windows::Win32::Graphics::Gdi::{CreateFontW, CreateSolidBrush, SetBkColor, SetTextColor};
        if prefer_web {
            // WebView2 needs an STA apartment on this thread.
            let _ = windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
            );
        }
        use windows::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
            GetClientRect, GetDlgItem, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW,
            GetWindowLongPtrW as GetLong, PostQuitMessage, RegisterClassW, SendMessageW,
            SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowTextW,
            TranslateMessage, CS_HREDRAW, CS_VREDRAW, GWL_USERDATA, HMENU, MSG, ShowWindow,
            SW_HIDE, SW_SHOW, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, WINDOW_EX_STYLE,
            WINDOW_STYLE, WNDCLASSW, WS_BORDER, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_TABSTOP,
            WS_VSCROLL, WS_VISIBLE,
        };
        use windows_core::PCWSTR;

        tracing::info!(root = %root.display(), prefer_web, "editor thread starting");
        let hinstance: HINSTANCE = match GetModuleHandleW(None) {
            Ok(module) => module.into(),
            Err(e) => {
                tracing::warn!(error = %e, "editor: GetModuleHandleW failed");
                if let Ok(mut slot) = PENDING_EDITOR_CLOSED.lock() {
                    *slot = Some(root.clone());
                }
                if launcher_hwnd != 0 {
                    let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                        HWND(launcher_hwnd as *mut core::ffi::c_void),
                        APP_MESSAGE,
                        WPARAM(APP_CODE_EDITOR_CLOSED as usize),
                        LPARAM(0),
                    );
                }
                return;
            }
        };
        let theme_settings = AppSettings::load_or_default(&AppSettings::path_next_to_exe());
        let theme_mode = theme_settings.theme_mode().to_string();
        let editor_dark = theme_settings.editor_effective_dark(windows_system_dark());
        let bg_brush = CreateSolidBrush(COLORREF(if editor_dark {
            0x001B_1610
        } else {
            0x00F3_F3F3
        }));
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(editor_proc),
            hInstance: hinstance,
            hbrBackground: bg_brush,
            lpszClassName: windows_core::w!("FluidOSEditor"),
            ..Default::default()
        };
        let _atom = RegisterClassW(&class);

        let title_wide = wide(&format!("FluidOS Editor — {}", root.display()));
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            windows_core::w!("FluidOSEditor"),
            PCWSTR(title_wide.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            100,
            60,
            960,
            660,
            None,
            None,
            hinstance,
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(error = %e, "editor: window creation failed");
                if let Ok(mut slot) = PENDING_EDITOR_CLOSED.lock() {
                    *slot = Some(root.clone());
                }
                if launcher_hwnd != 0 {
                    let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                        HWND(launcher_hwnd as *mut core::ffi::c_void),
                        APP_MESSAGE,
                        WPARAM(APP_CODE_EDITOR_CLOSED as usize),
                        LPARAM(0),
                    );
                }
                return;
            }
        };
        // The window is created without WS_VISIBLE; it must be shown
        // explicitly (previously missing entirely: the editor thread
        // ran its message loop on an invisible window).
        let _ = ShowWindow(hwnd, SW_SHOW);
        tracing::info!(hwnd = hwnd.0 as usize, "editor window shown");
        apply_titlebar_theme(hwnd, editor_dark);

        let files = collect_files(&root);
        let edit_brush = CreateSolidBrush(COLORREF(if editor_dark {
            0x0029_1D1E
        } else {
            0x00FF_FFFF
        }));
        let sidebar_brush = CreateSolidBrush(COLORREF(if editor_dark {
            0x001B_1610
        } else {
            0x00F3_F3F3
        }));
        let spinner_brush = CreateSolidBrush(COLORREF(if editor_dark {
            0x00A6_B814
        } else {
            0x0088_940D
        }));
        let font = CreateFontW(
            -16, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 4, 0, windows_core::w!("Segoe UI"),
        );
        let mut state = Box::new(EditorState {
            root: root.clone(),
            files,
            current: None,
            dirty: false,
            loading: false,
            font: font.0 as usize,
            brush_edit: edit_brush.0 as usize,
            launcher_hwnd,
            data_root,
            rich: false,
            web: None,
            console_sent: String::new(),
            draining: false,
            brush_sidebar: sidebar_brush.0 as usize,
            brush_spinner: spinner_brush.0 as usize,
            web_loading: false,
            loading_angle: 0,
            theme_mode: theme_mode.clone(),
            dark: editor_dark,
            theme_push_seen: 0,
        });
        // Box the state and stash its pointer NOW, before any code that
        // pumps messages (WebView2 creation below): a close during that
        // pump dispatches WM_DESTROY on this thread, and the handler needs
        // the pointer to post the closed notification. (Previously stashed
        // only after all setup, so an early close was silently dropped and
        // the supervisor kept the path in open_editors forever.)
        let state_ptr = Box::into_raw(state);
        let state = unsafe { &mut *state_ptr };
        SetWindowLongPtrW(hwnd, GWL_USERDATA, state_ptr as isize);

        let list_hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            windows_core::w!("LISTBOX"),
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_VSCROLL | WS_TABSTOP,
            16,
            16,
            220,
            520,
            hwnd,
            HMENU(IDC_FILELIST as *mut core::ffi::c_void),
            hinstance,
            None,
        );
        // Code area: RichEdit (syntax highlighting) when Msftedit is
        // available, plain EDIT otherwise. Both accept the same messages
        // used here; highlighting is skipped when not rich.
        let edit_style = WS_CHILD
                | WS_VISIBLE
                | WS_BORDER
                | WS_VSCROLL
                | WS_TABSTOP
                | WINDOW_STYLE(0x0004) // ES_MULTILINE
                | WINDOW_STYLE(0x0040) // ES_AUTOVSCROLL
                | WINDOW_STYLE(0x1000); // ES_WANTRETURN
        let rich_supported = LoadLibraryW(windows_core::w!("Msftedit.dll")).is_ok();
        let make_edit_control = |class: PCWSTR| {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                PCWSTR::null(),
                edit_style,
                252,
                16,
                640,
                520,
                hwnd,
                HMENU(IDC_EDIT as *mut core::ffi::c_void),
                hinstance,
                None,
            )
        };
        let (edit_hwnd, is_rich) = if rich_supported {
            match make_edit_control(windows_core::w!("RICHEDIT50W")) {
                Ok(created) => (Ok(created), true),
                Err(_) => (make_edit_control(windows_core::w!("EDIT")), false),
            }
        } else {
            (make_edit_control(windows_core::w!("EDIT")), false)
        };
        let status_hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            windows_core::w!("STATIC"),
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE,
            16,
            600,
            560,
            24,
            hwnd,
            HMENU(IDC_STATUS as *mut core::ffi::c_void),
            hinstance,
            None,
        );
        let buttons = [
            (IDC_SAVE, "Save", 592),
            (IDC_RUN, "Save and Restart", 692),
            (IDC_CLOSE, "Close", 852),
        ];
        for (id, label, x) in buttons {
            let label_wide = wide(label);
            let _ = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows_core::w!("BUTTON"),
                PCWSTR(label_wide.as_ptr()),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP,
                x,
                596,
                if id == IDC_RUN { 150 } else { 90 },
                30,
                hwnd,
                HMENU(id as *mut core::ffi::c_void),
                hinstance,
                None,
            );
        }
        // File operations under the list: name box + New/Rename/Delete.
        let _ = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            windows_core::w!("EDIT"),
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP,
            16,
            540,
            220,
            24,
            hwnd,
            HMENU(IDC_NAMEEDIT as *mut core::ffi::c_void),
            hinstance,
            None,
        );
        for (id, label, x) in [
            (IDC_NEWFILE, "New", 16),
            (IDC_RENAMEFILE, "Rename", 88),
            (IDC_DELETEFILE, "Delete", 160),
        ] {
            let label_wide = wide(label);
            let _ = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows_core::w!("BUTTON"),
                PCWSTR(label_wide.as_ptr()),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP,
                x,
                568,
                68,
                24,
                hwnd,
                HMENU(id as *mut core::ffi::c_void),
                hinstance,
                None,
            );
        }
        // Console pane (read-only tail of the experience supervisor.log).
        let _ = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            windows_core::w!("EDIT"),
            PCWSTR::null(),
            WS_CHILD
                | WS_VISIBLE
                | WS_BORDER
                | WS_VSCROLL
                | WINDOW_STYLE(0x0004) // ES_MULTILINE
                | WINDOW_STYLE(0x0040) // ES_AUTOVSCROLL
                | WINDOW_STYLE(0x0800), // ES_READONLY
            252,
            540,
            640,
            52,
            hwnd,
            HMENU(IDC_CONSOLE as *mut core::ffi::c_void),
            hinstance,
            None,
        );

        // Loading overlay: owner-drawn spinner ring (full client) +
        // label. Shown from window creation; raised above the
        // WebView2 after creation; hidden on page ready / fallback.
        let _ = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            windows_core::w!("STATIC"),
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(0x0000000D), // SS_OWNERDRAW
            0,
            0,
            944,
            621,
            hwnd,
            HMENU(IDC_LOADING as *mut core::ffi::c_void),
            hinstance,
            None,
        );
        let loading_label_text = wide("Loading editor…");
        let loading_label = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            windows_core::w!("STATIC"),
            PCWSTR(loading_label_text.as_ptr()),
            // Not WS_VISIBLE: the label is drawn by the spinner's own
            // WM_DRAWITEM paint now (a separate child control here
            // loses the z-order fight against the WebView2 surface).
            WS_CHILD | WINDOW_STYLE(0x00000001), // SS_CENTER
            352,
            348,
            240,
            24,
            hwnd,
            HMENU(IDC_LOADINGTEXT as *mut core::ffi::c_void),
            hinstance,
            None,
        );
        if let Ok(label) = loading_label {
            let _ = SendMessageW(label, 0x0030, WPARAM(font.0 as usize), LPARAM(1));
        }

        // WebView2/Monaco surface over the (hidden) native edit area.
        // Any failure leaves the RichEdit path fully intact.
        let monaco_dir = exe_dir().join("assets").join("monaco");
        let editor_env = std::env::var("FLUIDOS_EDITOR").unwrap_or_default();
        let monaco_exists = monaco_dir.join("index.html").exists();
        tracing::info!(
            prefer_web,
            editor_env = %editor_env,
            monaco_dir = %monaco_dir.display(),
            monaco_exists,
            "editor: web gate"
        );
        let want_web = prefer_web && editor_env != "richedit" && monaco_exists;
        if want_web {
            state.web_loading = true;
            let _ = SetTimer(hwnd, 2, 16, None);
            // Hide native chrome before creation so the window never
            // flashes native controls; the native loading spinner
            // covers the whole load until the page signals ready.
            editor_set_native_visible(hwnd, false);
            let mut client_rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut client_rect);
            let client_w = (client_rect.right - client_rect.left).max(1);
            let client_h = (client_rect.bottom - client_rect.top).max(1);
            let web_result = webedit::try_create(hwnd.0 as usize, 0, 0, client_w, client_h, &monaco_dir);
            // A close during the pumping creation above dispatched
            // WM_DESTROY on this thread: it already posted the closed
            // notification and freed the state box. Bail out without
            // touching the (freed) state again.
            if !windows::Win32::UI::WindowsAndMessaging::IsWindow(hwnd).as_bool() {
                tracing::info!(experience = %root.display(), "editor: window closed during WebView2 creation; thread exiting");
                return;
            }
            match web_result {
                Ok(editor) => {
                    // Web mode: the page renders the whole interior;
                    // native controls stay hidden (they are restored
                    // only if WebView2 creation fails).
                    editor_set_native_visible(hwnd, false);
                    state.web = Some(editor);
                    for id in [IDC_LOADING, IDC_LOADINGTEXT] {
                        if let Ok(ctrl) = GetDlgItem(hwnd, id) {
                            let _ = SetWindowPos(
                                ctrl,
                                HWND_TOP,
                                0,
                                0,
                                0,
                                0,
                                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                            );
                        }
                    }
                    tracing::info!(experience = %root.display(), "editor: WebView2 surface created");
                }
                Err(e) => {
                    editor_hide_loading(hwnd, state);
                    editor_set_native_visible(hwnd, true);
                    tracing::warn!(error = %e, "editor: WebView2 unavailable, using RichEdit");
                }
            }
        }

        if !want_web {
            editor_hide_loading(hwnd, state);
        }
        if let (Ok(list), Ok(edit), Ok(status)) = (list_hwnd, edit_hwnd, status_hwnd) {
            let _ = SendMessageW(
                list,
                0x0030, // WM_SETFONT
                WPARAM(font.0 as usize),
                LPARAM(1),
            );
            let _ = SendMessageW(
                edit,
                0x0030,
                WPARAM(font.0 as usize),
                LPARAM(1),
            );
            let _ = SendMessageW(
                status,
                0x0030,
                WPARAM(font.0 as usize),
                LPARAM(1),
            );
            state.rich = is_rich;
            if is_rich {
                // EM_SETBKGNDCOLOR (1091) to the editor background.
                let _ = SendMessageW(edit, 1091, WPARAM(0), LPARAM(if state.dark { 0x001D_1E29 } else { 0x00FF_FFFF }));
            }
            for id in [IDC_NAMEEDIT, IDC_CONSOLE] {
                if let Ok(ctrl) = GetDlgItem(hwnd, id) {
                    let _ = SendMessageW(ctrl, 0x0030, WPARAM(font.0 as usize), LPARAM(1));
                }
            }
            let _ = SetTimer(hwnd, 1, 500, None);
            for relative in &state.files {
                let label = wide(&relative.display().to_string());
                let _ = SendMessageW(
                    list,
                    0x0180, // LB_ADDSTRING
                    WPARAM(0),
                    LPARAM(label.as_ptr() as isize),
                );
            }
            let initial = wide("Pick a file on the left. Save writes it; Save and Restart applies it.");
            let _ = SetWindowTextW(status, PCWSTR(initial.as_ptr()));
            // Open main.js (else the first file) immediately so the code
            // area is populated on a fresh editor instead of staying
            // blank until a list click lands.
            let initial_file = state
                .files
                .iter()
                .find(|f| f.file_name().map(|n| n == "main.js").unwrap_or(false))
                .or_else(|| state.files.first())
                .cloned();
            if let Some(relative) = initial_file {
                if let Some(index) = state.files.iter().position(|f| f == &relative) {
                    let _ = SendMessageW(list, 0x0186, WPARAM(index), LPARAM(0)); // LB_SETCURSEL
                }
                editor_load_file(hwnd, &mut *state, &relative);
            }
            // (State pointer was stashed in GWL_USERDATA right after state
            // creation, before any message-pumping setup — see above.)
            // Keep hwnds reachable from proc via well-known ids:
            // proc finds children with GetDlgItem.
            let mut message = MSG::default();
            loop {
                let r = GetMessageW(&mut message, None, 0, 0);
                if !r.as_bool() {
                    break;
                }
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
}

unsafe fn editor_state(hwnd: windows::Win32::Foundation::HWND) -> Option<&'static mut EditorState> {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWL_USERDATA};
    let ptr = GetWindowLongPtrW(hwnd, GWL_USERDATA);
    if ptr == 0 {
        None
    } else {
        Some(&mut *(ptr as *mut EditorState))
    }
}

/// True when Windows is in dark mode (AppsUseLightTheme == 0).
/// Any registry failure defaults to dark (the long-standing look).
fn windows_system_dark() -> bool {
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    };
    let sub_wide = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let name_wide = wide("AppsUseLightTheme");
    unsafe {
        let mut key = HKEY(std::ptr::null_mut());
        let ret = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            windows_core::PCWSTR(sub_wide.as_ptr()),
            0,
            KEY_READ,
            &mut key,
        );
        if ret.0 != 0 {
            return true;
        }
        let mut value: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let ret = RegQueryValueExW(
            key,
            windows_core::PCWSTR(name_wide.as_ptr()),
            None,
            None,
            Some(&mut value as *mut u32 as *mut u8),
            Some(&mut size),
        );
        let _ = RegCloseKey(key);
        if ret.0 != 0 {
            return true;
        }
        value == 0
    }
}

/// Force a window caption to the effective theme (dark/light)
/// regardless of the Windows personalization setting. The frame
/// refresh matters: changing the DWM attribute alone does not
/// repaint the caption until a resize/reopen forces it.
fn apply_titlebar_theme(hwnd: windows::Win32::Foundation::HWND, dark: bool) {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, SendMessageW, SetWindowPos, HWND_TOP, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WM_NCACTIVATE,
    };
    let value: i32 = if dark { 1 } else { 0 };
    unsafe {
        if let Err(e) = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &value as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        ) {
            tracing::warn!(dark, error = %e, "titlebar: DwmSetWindowAttribute failed");
        }
        let _ = SetWindowPos(
            hwnd,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        // The caption is drawn by DWM and does not repaint on attribute
        // change (RedrawWindow/SetWindowPos don't reach it; only
        // activation/restore does — SO 74667186). Toggle WM_NCACTIVATE
        // away and back so DWM redraws the caption, ending in the
        // window's real activation state.
        let active = GetForegroundWindow().0 == hwnd.0;
        let first = if active { 0 } else { 1 };
        let _ = SendMessageW(hwnd, WM_NCACTIVATE, WPARAM(first), LPARAM(0));
        let _ = SendMessageW(hwnd, WM_NCACTIVATE, WPARAM(1 - first), LPARAM(0));
    }
}

fn editor_send_theme(state: &EditorState) {
    editor_web_send(
        state,
        serde_json::json!({
            "type": "theme",
            "mode": state.theme_mode,
            "effective": if state.dark { "dark" } else { "light" },
        }),
    );
}

fn editor_apply_theme(
    hwnd: windows::Win32::Foundation::HWND,
    state: &mut EditorState,
    dark: bool,
) {
    let changed = state.dark != dark;
    state.dark = dark;
    // Body first, caption last: the titlebar repaint is synchronous
    // while the body (web message / RichEdit paint) is deferred, so
    // flipping the caption first makes header and body land in
    // different frames. Send/paint the body, then the caption.
    editor_send_theme(state);
    if changed && state.rich {
        // RichEdit fallback: recreate brushes and repaint so the
        // native editor follows the theme live too.
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, HGDIOBJ, InvalidateRect, UpdateWindow};
        use windows::Win32::UI::WindowsAndMessaging::{GetDlgItem, SendMessageW};
        let mk = |c: u32| unsafe { CreateSolidBrush(windows::Win32::Foundation::COLORREF(c)).0 as usize };
        let old = [state.brush_edit, state.brush_sidebar, state.brush_spinner];
        state.brush_edit = mk(if dark { 0x0029_1D1E } else { 0x00FF_FFFF });
        state.brush_sidebar = mk(if dark { 0x001B_1610 } else { 0x00F3_F3F3 });
        state.brush_spinner = mk(if dark { 0x00A6_B814 } else { 0x0088_940D });
        unsafe {
            for old_brush in old {
                let _ = DeleteObject(HGDIOBJ(old_brush as *mut core::ffi::c_void));
            }
            if let Ok(edit) = GetDlgItem(hwnd, IDC_EDIT) {
                let _ = SendMessageW(edit, 1091, WPARAM(0), LPARAM(if dark { 0x001D_1E29 } else { 0x00FF_FFFF }));
            }
            let _ = InvalidateRect(hwnd, None, true);
            // Synchronous paint now, while we're still in the toggle
            // handler, so the body flips in the same frame as the
            // caption applied below.
            let _ = UpdateWindow(hwnd);
        }
    }
    // Caption last, one frame later (see launcher theme_dirty): body
    // surfaces (web message to WebView2/Monaco, RichEdit paint) present
    // asynchronously, while apply_titlebar_theme repaints the DWM
    // caption synchronously. Pausing briefly after issuing the body
    // lets it present first so header and body land together.
    std::thread::sleep(std::time::Duration::from_millis(33));
    apply_titlebar_theme(hwnd, dark);
}

fn editor_hide_loading(hwnd: windows::Win32::Foundation::HWND, state: &mut EditorState) {
    use windows::Win32::UI::WindowsAndMessaging::{GetDlgItem, KillTimer, ShowWindow, SW_HIDE};
    state.web_loading = false;
    unsafe {
        let _ = KillTimer(hwnd, 2);
        for id in [IDC_LOADING, IDC_LOADINGTEXT] {
            if let Ok(ctrl) = GetDlgItem(hwnd, id) {
                let _ = ShowWindow(ctrl, SW_HIDE);
            }
        }
    }
}

fn editor_set_native_visible(hwnd: windows::Win32::Foundation::HWND, visible: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{GetDlgItem, ShowWindow, SW_HIDE, SW_SHOW};
    let cmd = if visible { SW_SHOW } else { SW_HIDE };
    unsafe {
        for id in [
            IDC_FILELIST,
            IDC_EDIT,
            IDC_STATUS,
            IDC_SAVE,
            IDC_RUN,
            IDC_CLOSE,
            IDC_NAMEEDIT,
            IDC_NEWFILE,
            IDC_RENAMEFILE,
            IDC_DELETEFILE,
            IDC_CONSOLE,
        ] {
            if let Ok(ctrl) = GetDlgItem(hwnd, id) {
                let _ = ShowWindow(ctrl, cmd);
            }
        }
    }
}

fn editor_set_status(hwnd: windows::Win32::Foundation::HWND, text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{GetDlgItem, SetWindowTextW};
    use windows_core::PCWSTR;
    unsafe {
        let status = GetDlgItem(hwnd, IDC_STATUS).unwrap_or_default();
        if !status.0.is_null() {
            let text_wide = wide(text);
            let _ = SetWindowTextW(status, PCWSTR(text_wide.as_ptr()));
        }
        // Mirror to the web interior when active (native control hidden).
        let raw = editor_state(hwnd).and_then(|st| st.web.as_ref().map(|w| w.webview_raw));
        if let Some(raw) = raw {
            let _ = webedit::send_message(
                raw,
                &serde_json::json!({ "type": "status", "text": text }),
            );
        }
    }
}

fn editor_refresh_list(
    hwnd: windows::Win32::Foundation::HWND,
    state: &mut EditorState,
) {
    use windows::Win32::UI::WindowsAndMessaging::{GetDlgItem, SendMessageW};
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    unsafe {
        let list = GetDlgItem(hwnd, IDC_FILELIST).unwrap_or_default();
        if list.0.is_null() {
            return;
        }
        let _ = SendMessageW(list, 0x0184, WPARAM(0), LPARAM(0)); // LB_RESETCONTENT
        state.files = collect_files(&state.root);
        for relative in &state.files {
            let label = wide(&relative.display().to_string());
            let _ = SendMessageW(list, 0x0180, WPARAM(0), LPARAM(label.as_ptr() as isize));
        }
        if let Some(current) = &state.current {
            if let Some(index) = state.files.iter().position(|f| f == current) {
                let _ = SendMessageW(list, 0x0186, WPARAM(index), LPARAM(0)); // LB_SETCURSEL
            }
        }
    }
    editor_send_files(state);
}

fn editor_refresh_console(
    hwnd: windows::Win32::Foundation::HWND,
    state: &mut EditorState,
) {
    use windows::Win32::UI::WindowsAndMessaging::{GetDlgItem, SetWindowTextW};
    use windows_core::PCWSTR;
    let name = experience_name(&state.root);
    let log_path = state
        .data_root
        .join(sanitize_name(&name))
        .join("supervisor.log");
    let content = std::fs::read_to_string(&log_path).unwrap_or_default();
    let mut lines: Vec<&str> = content.lines().rev().take(8).collect();
    lines.reverse();
    let raw_tail = if lines.is_empty() {
        "(no experience output yet)".to_string()
    } else {
        lines.join("\n")
    };
    let tail = strip_ansi(&raw_tail);
    unsafe {
        let console = GetDlgItem(hwnd, IDC_CONSOLE).unwrap_or_default();
        if !console.0.is_null() && read_edit_text(console.0 as usize) != tail {
            let text = wide(&tail);
            let _ = SetWindowTextW(console, PCWSTR(text.as_ptr()));
        }
    }
    if state.web.is_some() && state.console_sent != tail {
        state.console_sent = tail.clone();
        editor_web_send(
            state,
            serde_json::json!({ "type": "console", "text": tail }),
        );
    }
}

/// Remove ANSI escape sequences (ESC [ ... final-byte) left in log
/// files written before child logging switched to plain text.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Header-based info for binary assets selected in the editor
/// (format, pixel dimensions where the header carries them, size).
fn editor_image_info(path: &Path) -> String {
    use std::io::Read;
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut head = vec![0u8; 8192];
    let read_len = std::fs::File::open(path)
        .map(|mut f| {
            let mut limited = f.by_ref().take(8192);
            limited.read(&mut head).unwrap_or(0)
        })
        .unwrap_or(0);
    head.truncate(read_len);
    let be32 = |o: usize| -> u32 {
        if o + 4 <= head.len() {
            u32::from_be_bytes([head[o], head[o + 1], head[o + 2], head[o + 3]])
        } else {
            0
        }
    };
    let le16 = |o: usize| -> u16 {
        if o + 2 <= head.len() {
            u16::from_le_bytes([head[o], head[o + 1]])
        } else {
            0
        }
    };
    let le32 = |o: usize| -> i32 {
        if o + 4 <= head.len() {
            i32::from_le_bytes([head[o], head[o + 1], head[o + 2], head[o + 3]])
        } else {
            0
        }
    };
    let dims = if head.len() >= 24 && &head[1..4] == b"PNG" {
        format!("PNG image, {}x{}", be32(16), be32(20))
    } else if head.len() >= 10 && (&head[0..4] == b"GIF8") {
        format!("GIF image, {}x{}", le16(6), le16(8))
    } else if head.len() >= 26 && &head[0..2] == b"BM" {
        format!("BMP image, {}x{}", le32(18), le32(22).abs())
    } else if head.len() >= 4 && head[0] == 0xFF && head[1] == 0xD8 {
        // JPEG: walk markers to the first start-of-frame.
        let mut found = "JPEG image".to_string();
        let mut i = 2usize;
        while i + 9 < head.len() {
            if head[i] != 0xFF {
                break;
            }
            let marker = head[i + 1];
            let seg_len = u16::from_be_bytes([head[i + 2], head[i + 3]]) as usize;
            if (0xC0..=0xCF).contains(&marker) && ![0xC4, 0xC8, 0xCC].contains(&marker) {
                let h = u16::from_be_bytes([head[i + 5], head[i + 6]]);
                let w = u16::from_be_bytes([head[i + 7], head[i + 8]]);
                found = format!("JPEG image, {w}x{h}");
                break;
            }
            if seg_len < 2 {
                break;
            }
            i += 2 + seg_len;
        }
        found
    } else if head.len() >= 8 && le16(2) <= 2 && le16(4) >= 1 {
        let w = if head[6] == 0 { 256 } else { head[6] as u32 };
        let h = if head[7] == 0 { 256 } else { head[7] as u32 };
        format!("ICO icon, first image {w}x{h}")
    } else {
        "binary file".to_string()
    };
    format!("{dims} · {size} bytes")
}

/// Apply one styled run in a RichEdit control.
fn editor_apply_run(
    edit: windows::Win32::Foundation::HWND,
    start: i32,
    end: i32,
    color: windows::Win32::Foundation::COLORREF,
    bold: bool,
    italic: bool,
) {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::Controls::RichEdit::{
        CHARFORMAT2W, CFE_BOLD, CFE_EFFECTS, CFE_ITALIC, CFM_BOLD, CFM_COLOR, CFM_ITALIC, EM_EXSETSEL,
        EM_SETCHARFORMAT,
    };
    use windows::Win32::UI::WindowsAndMessaging::SendMessageW;
    #[repr(C)]
    struct CharRange {
        cp_min: i32,
        cp_max: i32,
    }
    unsafe {
        let mut cf = CHARFORMAT2W::default();
        cf.Base.cbSize = std::mem::size_of::<CHARFORMAT2W>() as u32;
        cf.Base.dwMask = CFM_COLOR;
        if bold {
            cf.Base.dwMask.0 |= CFM_BOLD.0;
            cf.Base.dwEffects = CFE_EFFECTS(CFE_BOLD.0);
        }
        if italic {
            cf.Base.dwMask.0 |= CFM_ITALIC.0;
            cf.Base.dwEffects.0 |= CFE_ITALIC.0;
        }
        cf.Base.crTextColor = color;
        cf.Base.bCharSet = windows::Win32::Graphics::Gdi::ANSI_CHARSET;
        let range = CharRange {
            cp_min: start,
            cp_max: end,
        };
        let _ = SendMessageW(
            edit,
            EM_EXSETSEL,
            WPARAM(0),
            LPARAM(&range as *const CharRange as isize),
        );
        let _ = SendMessageW(
            edit,
            EM_SETCHARFORMAT,
            WPARAM(1), // SCF_SELECTION
            LPARAM(&cf as *const CHARFORMAT2W as isize),
        );
    }
}

/// Lightweight JS syntax highlighting for the RichEdit code area:
/// comments, strings, numbers, keywords, Engine/console identifiers.
/// Token positions are character indices (RichEdit selection units).
fn editor_highlight(edit: windows::Win32::Foundation::HWND, content: &str, dark: bool) {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::UI::Controls::RichEdit::EM_EXSETSEL;
    use windows::Win32::UI::WindowsAndMessaging::SendMessageW;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    #[repr(C)]
    struct CharRange {
        cp_min: i32,
        cp_max: i32,
    }
    let (C_KEYWORD, C_STRING, C_COMMENT, C_NUMBER, C_IDENT) = if dark {
        (
            COLORREF(0x00D6_9C56), // #569CD6
            COLORREF(0x0078_91CE), // #CE9178
            COLORREF(0x0055_996A), // #6A9955
            COLORREF(0x00A8_CEB5), // #B5CEA8
            COLORREF(0x004F_C3C3), // #C3C34F-ish
        )
    } else {
        (
            COLORREF(0x00FF_0000), // #0000FF
            COLORREF(0x0015_15A3), // #A31515
            COLORREF(0x0000_8000), // #008000
            COLORREF(0x0058_8609), // #098658
            COLORREF(0x0026_5E79), // #795E26
        )
    };
    const KEYWORDS: &[&str] = &[
        "const", "let", "var", "function", "return", "if", "else", "for", "while", "await",
        "async", "new", "class", "import", "export", "from", "try", "catch", "throw",
        "switch", "case", "break", "continue", "typeof", "instanceof", "in", "of", "do",
        "void", "delete", "yield", "static", "extends", "super", "this", "null", "true",
        "false", "undefined",
    ];
    let chars: Vec<char> = content.chars().collect();
    let len = chars.len();
    let mut i = 0usize;
    while i < len {
        let c = chars[i];
        let next = if i + 1 < len { chars[i + 1] } else { '\0' };
        if c == '/' && next == '/' {
            let start = i;
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            editor_apply_run(edit, start as i32, i as i32, C_COMMENT, false, true);
        } else if c == '/' && next == '*' {
            let start = i;
            i += 2;
            while i + 1 < len && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(len);
            editor_apply_run(edit, start as i32, i as i32, C_COMMENT, false, true);
        } else if c == '"' || c == '\'' || c == '`' {
            let quote = c;
            let start = i;
            i += 1;
            while i < len {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            editor_apply_run(edit, start as i32, i.min(len) as i32, C_STRING, false, false);
        } else if c.is_ascii_digit() {
            let start = i;
            while i < len
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '.' || chars[i] == '_')
            {
                i += 1;
            }
            editor_apply_run(edit, start as i32, i as i32, C_NUMBER, false, false);
        } else if c.is_ascii_alphabetic() || c == '_' || c == '$' {
            let start = i;
            while i < len && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if KEYWORDS.contains(&word.as_str()) {
                editor_apply_run(edit, start as i32, i as i32, C_KEYWORD, true, false);
            } else if word == "Engine" || word == "console" {
                editor_apply_run(edit, start as i32, i as i32, C_IDENT, true, false);
            }
        } else {
            i += 1;
        }
    }
    // Collapse the selection to the end so typing continues at the end.
    let total = len as i32;
    let range = CharRange {
        cp_min: total,
        cp_max: total,
    };
    unsafe {
        let _ = SendMessageW(
            edit,
            EM_EXSETSEL,
            WPARAM(0),
            LPARAM(&range as *const CharRange as isize),
        );
    }
}

fn monaco_language(path: &Path) -> &'static str {
    match path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .as_deref()
    {
        Some("js") | Some("mjs") => "javascript",
        Some("json") => "json",
        Some("md") => "markdown",
        Some("html") | Some("htm") => "html",
        Some("css") => "css",
        _ => "plaintext",
    }
}

fn editor_display_slash(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

fn editor_files_json(state: &EditorState) -> Vec<String> {
    state
        .files
        .iter()
        .map(|f| editor_display_slash(f))
        .collect()
}

fn editor_web_send(state: &EditorState, value: serde_json::Value) {
    if let Some(web) = state.web.as_ref() {
        let _ = webedit::send_message(web.webview_raw, &value);
    }
}

fn editor_send_files(state: &EditorState) {
    editor_web_send(
        state,
        serde_json::json!({
            "type": "files",
            "files": editor_files_json(state),
            "current": state.current.as_ref().map(|p| editor_display_slash(p)),
        }),
    );
}

fn editor_send_saved(state: &EditorState) {
    editor_web_send(
        state,
        serde_json::json!({
            "type": "saved",
            "file": state.current.as_ref().map(|p| editor_display_slash(p)),
        }),
    );
}

/// Native-fallback confirmation (web mode prompts in-page instead).
fn editor_confirm_native(
    hwnd: windows::Win32::Foundation::HWND,
    title: &str,
    body: &str,
) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDOK, MB_ICONWARNING, MB_OKCANCEL,
    };
    let title_wide = wide(title);
    let body_wide = wide(body);
    unsafe {
        MessageBoxW(
            hwnd,
            windows_core::PCWSTR(body_wide.as_ptr()),
            windows_core::PCWSTR(title_wide.as_ptr()),
            MB_OKCANCEL | MB_ICONWARNING,
        ) == IDOK
    }
}

fn editor_request_restart(state: &EditorState) {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
    if let Ok(mut slot) = PENDING_EDITOR_RUN.lock() {
        *slot = Some(state.root.clone());
    }
    if state.launcher_hwnd != 0 {
        let launcher = HWND(state.launcher_hwnd as *mut core::ffi::c_void);
        let _ = unsafe {
            PostMessageW(
                launcher,
                APP_MESSAGE,
                WPARAM(APP_CODE_EDITOR_RUN as usize),
                LPARAM(0),
            )
        };
    }
}

/// Write the currently open file. Text comes from the web page when
/// it drives the save; otherwise the WebView2 slot / native edit text
/// is used. Returns false (status already set) on any failure so
/// callers like Save and Restart can abort.
fn editor_save_current(
    hwnd: windows::Win32::Foundation::HWND,
    state: &mut EditorState,
    text: Option<String>,
) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetDlgItem, GetWindowTextLengthW, GetWindowTextW,
    };
    let Some(relative) = state.current.clone() else {
        editor_set_status(hwnd, "Open a file first");
        return false;
    };
    if is_binary_file(&relative) {
        editor_set_status(
            hwnd,
            "Binary file — saving disabled (would overwrite the file)",
        );
        return false;
    }
    let text = match text {
        Some(t) => t,
        None => {
            if let Some(web) = state.web.as_ref() {
                web.content.lock().map(|s| s.clone()).unwrap_or_default()
            } else {
                unsafe {
                    let edit = GetDlgItem(hwnd, IDC_EDIT).unwrap_or_default();
                    let len = GetWindowTextLengthW(edit).max(0) as usize;
                    let mut buffer = vec![0u16; len + 1];
                    let copied = GetWindowTextW(edit, &mut buffer);
                    String::from_utf16_lossy(
                        &buffer[..(copied.max(0) as usize).min(buffer.len())],
                    )
                }
            }
        }
    };
    match std::fs::write(state.root.join(&relative), text) {
        Ok(()) => {
            state.dirty = false;
            editor_set_status(hwnd, &format!("Saved {}", relative.display()));
            true
        }
        Err(e) => {
            editor_set_status(hwnd, &format!("Save failed: {e}"));
            false
        }
    }
}

fn editor_create_file(
    hwnd: windows::Win32::Foundation::HWND,
    state: &mut EditorState,
    name: &str,
) {
    let name = name.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == ".." {
        editor_set_status(hwnd, "Type a file name first (no folders)");
        return;
    }
    let relative = PathBuf::from(name);
    let full = state.root.join(&relative);
    if full.exists() {
        editor_set_status(hwnd, &format!("{name} already exists"));
        return;
    }
    match std::fs::write(&full, "") {
        Ok(()) => {
            state.current = Some(relative.clone());
            editor_refresh_list(hwnd, state);
            editor_load_file(hwnd, state, &relative);
            editor_set_status(hwnd, &format!("Created {name} — type code and Save"));
        }
        Err(e) => editor_set_status(hwnd, &format!("Create failed: {e}")),
    }
}

/// Rename 'from' to the plain file name 'new_name' in the same folder.
fn editor_rename_file(
    hwnd: windows::Win32::Foundation::HWND,
    state: &mut EditorState,
    from: &Path,
    new_name: &str,
) {
    let new_name = new_name.trim();
    if new_name.is_empty()
        || new_name.contains('/')
        || new_name.contains('\\')
        || new_name == ".."
    {
        editor_set_status(hwnd, "Type a plain file name (no folders)");
        return;
    }
    let relative = from
        .parent()
        .map(|parent| parent.join(new_name))
        .unwrap_or_else(|| PathBuf::from(new_name));
    if relative == from {
        return;
    }
    let full = state.root.join(&relative);
    if full.exists() {
        editor_set_status(hwnd, &format!("{new_name} already exists"));
        return;
    }
    match std::fs::rename(state.root.join(from), &full) {
        Ok(()) => {
            if state.current.as_deref() == Some(from) {
                state.current = Some(relative.clone());
            }
            editor_refresh_list(hwnd, state);
            editor_set_status(
                hwnd,
                &format!("Renamed {} to {}", from.display(), relative.display()),
            );
        }
        Err(e) => editor_set_status(hwnd, &format!("Rename failed: {e}")),
    }
}

/// Delete the currently open file (callers prompt first).
fn editor_delete_current(
    hwnd: windows::Win32::Foundation::HWND,
    state: &mut EditorState,
) {
    use windows::Win32::UI::WindowsAndMessaging::{GetDlgItem, SetWindowTextW};
    let Some(current) = state.current.clone() else {
        editor_set_status(hwnd, "Open a file first");
        return;
    };
    match std::fs::remove_file(state.root.join(&current)) {
        Ok(()) => {
            state.current = None;
            state.dirty = false;
            editor_refresh_list(hwnd, state);
            unsafe {
                let edit = GetDlgItem(hwnd, IDC_EDIT).unwrap_or_default();
                let empty = wide("");
                let _ = SetWindowTextW(edit, windows_core::PCWSTR(empty.as_ptr()));
            }
            if let Some(web) = state.web.as_ref() {
                let _ = webedit::set_content(web.webview_raw, "", "plaintext");
            }
            editor_set_status(hwnd, &format!("Deleted {}", current.display()));
        }
        Err(e) => editor_set_status(hwnd, &format!("Delete failed: {e}")),
    }
}

/// WebView2 exists but the page/Monaco failed to load: tear the web
/// surface down and continue in the native RichEdit editor so the
/// user always gets a working editor.
fn editor_fallback_to_native(
    hwnd: windows::Win32::Foundation::HWND,
    state: &mut EditorState,
) {
    let Some(web) = state.web.take() else {
        return;
    };
    editor_hide_loading(hwnd, state);
    webedit::shutdown(web.controller_raw, web.webview_raw);
    editor_set_native_visible(hwnd, true);
    let current = state.current.clone();
    if let Some(relative) = current {
        editor_load_file(hwnd, state, &relative);
    }
    editor_set_status(
        hwnd,
        "Web editor failed to load — using RichEdit fallback",
    );
    tracing::warn!(
        experience = %state.root.display(),
        "editor: fell back to RichEdit after web load failure"
    );
}

fn editor_handle_web_message(
    hwnd: windows::Win32::Foundation::HWND,
    state: &mut EditorState,
    value: &serde_json::Value,
) {
    use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;
    let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match kind {
        "ready" => {
            // Page finished loading: (re)send open state in case the
            // first send raced navigation.
            match state.current.clone() {
                Some(current) => editor_load_file(hwnd, state, &current),
                None => editor_send_files(state),
            }
            editor_hide_loading(hwnd, state);
            editor_send_theme(state);
        }
        "content" => {
            if !state.loading {
                state.dirty = true;
            }
        }
        "save" => {
            let text = value
                .get("text")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if editor_save_current(hwnd, state, text) {
                editor_send_saved(state);
            }
        }
        "saveAndRestart" => {
            let text = value
                .get("text")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if editor_save_current(hwnd, state, text) {
                editor_send_saved(state);
                editor_request_restart(state);
                editor_set_status(hwnd, "Saved — restarting experience…");
            }
            // Save failed: status already explains; do not restart.
        }
        "delete" => editor_delete_current(hwnd, state),
        "new" => {
            let name = value.get("name").and_then(|v| v.as_str()).unwrap_or("");
            editor_create_file(hwnd, state, name);
        }
        "rename" => {
            let from_name = value.get("from").and_then(|v| v.as_str()).unwrap_or("");
            let to_name = value.get("to").and_then(|v| v.as_str()).unwrap_or("");
            match state
                .files
                .iter()
                .find(|f| editor_display_slash(f) == from_name)
                .cloned()
            {
                Some(from) => editor_rename_file(hwnd, state, &from, to_name),
                None => editor_set_status(hwnd, "File not found"),
            }
        }
        "openFile" => {
            let name = value.get("name").and_then(|v| v.as_str()).unwrap_or("");
            match state
                .files
                .iter()
                .find(|f| editor_display_slash(f) == name)
                .cloned()
            {
                Some(relative) => editor_load_file(hwnd, state, &relative),
                None => editor_set_status(hwnd, "File not found"),
            }
        }
        "loadFailed" => editor_fallback_to_native(hwnd, state),
        "themeCycle" => {
            use windows::Win32::Foundation::{LPARAM, WPARAM};
            let next = match state.theme_mode.as_str() {
                "dark" => "light",
                "light" => "system",
                _ => "dark",
            };
            state.theme_mode = next.to_string();
            if let Ok(mut slot) = PENDING_THEME.lock() {
                *slot = Some(next.to_string());
            }
            if state.launcher_hwnd != 0 {
                let launcher = windows::Win32::Foundation::HWND(
                    state.launcher_hwnd as *mut core::ffi::c_void,
                );
                let _ = unsafe {
                    windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                        launcher,
                        APP_MESSAGE,
                        WPARAM(APP_CODE_THEME as usize),
                        LPARAM(0),
                    )
                };
            }
            let dark = match next {
                "dark" => true,
                "light" => false,
                _ => windows_system_dark(),
            };
            editor_apply_theme(hwnd, state, dark);
        }
        "cancel" => {
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        _ => {}
    }
}

/// Drain queued page messages. Sends pump messages, so a drain can be
/// re-entered from a nested pump; the draining flag defers nested
/// calls to the outer loop (which re-checks the queue).
fn editor_drain_web_messages(
    hwnd: windows::Win32::Foundation::HWND,
    state: &mut EditorState,
) {
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;
    if state.draining {
        return;
    }
    let pending = match state.web.as_ref() {
        Some(web) => web.pending.clone(),
        None => return,
    };
    state.draining = true;
    let mut destroyed = false;
    while !destroyed {
        let batch: Vec<serde_json::Value> = match pending.lock() {
            Ok(mut slot) => std::mem::take(&mut *slot),
            Err(_) => break,
        };
        if batch.is_empty() {
            break;
        }
        for value in &batch {
            editor_handle_web_message(hwnd, state, value);
            if !unsafe { IsWindow(hwnd) }.as_bool() {
                destroyed = true;
                break;
            }
        }
    }
    if !destroyed {
        state.draining = false;
    }
}

fn editor_load_file(
    hwnd: windows::Win32::Foundation::HWND,
    state: &mut EditorState,
    relative: &Path,
) {
    use windows::Win32::UI::WindowsAndMessaging::{GetDlgItem, SendMessageW, SetWindowTextW};
    use windows_core::PCWSTR;
    unsafe {
        let edit = GetDlgItem(hwnd, IDC_EDIT).unwrap_or_default();
        let full = state.root.join(relative);
        state.current = Some(relative.to_path_buf());
        state.loading = true;
        if state.web.is_some() {
            let web_raw = state.web.as_ref().map(|w| w.webview_raw).unwrap_or(0);
            let binary = is_binary_file(relative);
            let (shown, language) = if binary {
                let info = editor_image_info(&full);
                (
                    format!(
                        "[Binary file — editing disabled]\n\n{}\n\n{}",
                        relative.display(),
                        info
                    ),
                    "plaintext",
                )
            } else {
                (
                    std::fs::read_to_string(&full)
                        .unwrap_or_else(|_| "/* could not read file */".to_string()),
                    monaco_language(relative),
                )
            };
            if let Some(web) = state.web.as_ref() {
                if let Ok(mut slot) = web.content.lock() {
                    *slot = shown.clone();
                }
            }
            let _ = webedit::set_content(web_raw, &shown, language);
            let _ = webedit::send_message(
                web_raw,
                &serde_json::json!({
                    "type": "open",
                    "file": editor_display_slash(relative),
                    "files": editor_files_json(state),
                    "language": language,
                    "binary": binary,
                    "content": shown,
                }),
            );
            state.loading = false;
            state.dirty = false;
            editor_set_status(hwnd, &format!("{} — saved", relative.display()));
            editor_refresh_console(hwnd, state);
            return;
        }
        if is_binary_file(relative) {
            let info = editor_image_info(&full);
            let shown = format!(
                "[Binary file — editing disabled]\n\n{}\n\n{}",
                relative.display(),
                info
            );
            let text = wide(&shown);
            let _ = SetWindowTextW(edit, PCWSTR(text.as_ptr()));
            let _ = SendMessageW(edit, 0x00CF, WPARAM(1), LPARAM(0)); // EM_SETREADONLY
        } else {
            let _ = SendMessageW(edit, 0x00CF, WPARAM(0), LPARAM(0));
            let content = std::fs::read_to_string(&full)
                .unwrap_or_else(|_| "/* could not read file */".to_string());
            let content_wide = wide(&content);
            match SetWindowTextW(edit, PCWSTR(content_wide.as_ptr())) {
                Ok(()) => tracing::info!(
                    file = %relative.display(),
                    bytes = content.len(),
                    "editor: file loaded into edit control"
                ),
                Err(e) => tracing::warn!(
                    file = %relative.display(),
                    error = %e,
                    "editor: SetWindowTextW failed"
                ),
            }
            let is_js = relative
                .extension()
                .map(|e| {
                    let ext = e.to_string_lossy().to_ascii_lowercase();
                    ext == "js" || ext == "mjs"
                })
                .unwrap_or(false);
            if state.rich && is_js {
                editor_highlight(edit, &content, state.dark);
            }
        }
        state.loading = false;
        state.dirty = false;
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        editor_set_status(hwnd, &format!("{} — saved", relative.display()));
        editor_refresh_console(hwnd, state);
    }
}

unsafe extern "system" fn editor_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::{COLORREF, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{SetBkColor, SetTextColor};
    use windows::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, DestroyWindow, GetDlgItem, GetWindowTextLengthW, GetWindowTextW,
        PostMessageW, PostQuitMessage, SendMessageW, SetWindowTextW,
    };
    const WM_COMMAND: u32 = 0x0111;
    const WM_CTLCOLOREDIT: u32 = 0x0133;
    const WM_CTLCOLORLISTBOX: u32 = 0x0134;
    const WM_CTLCOLORSTATIC: u32 = 0x0138;
    unsafe {
        if msg == webedit::WM_EDITOR_WEB {
            if let Some(state) = editor_state(hwnd) {
                editor_drain_web_messages(hwnd, state);
            }
            return LRESULT(0);
        }
        match msg {
            0x002B => {
                // WM_DRAWITEM: native loading spinner ring.
                if let Some(state) = editor_state(hwnd) {
                    let dis = unsafe {
                        &*(lparam.0
                            as *const windows::Win32::UI::Controls::DRAWITEMSTRUCT)
                    };
                    if dis.CtlID == IDC_LOADING as u32 {
                        use windows::Win32::Graphics::Gdi::{
                            CreateCompatibleBitmap, CreateCompatibleDC, DT_CENTER,
                            DT_SINGLELINE, DeleteDC, DeleteObject, DrawTextW, FillRect,
                            GetStockObject, Polygon, SRCCOPY, SelectObject, SetBkMode,
                            SetStretchBltMode, SetTextColor, StretchBlt, HBRUSH, HGDIOBJ,
                            HALFTONE, NULL_PEN, TRANSPARENT,
                        };
                        use windows::Win32::Foundation::POINT;
                        let dc = dis.hDC;
                        let rc = dis.rcItem;
                        let cx = (rc.left + rc.right) / 2;
                        let cy = (rc.top + rc.bottom) / 2;
                        let r = 23i32;
                        let inner = r - 6;
                        // Ring segment as one filled polygon: outer arc sweeping
                        // 270 degrees from the current angle, then back along the
                        // inner arc. GDI Polygon() has no anti-aliasing (hard
                        // stair-step edges), so render at 4x into a memory
                        // bitmap and StretchBlt it down with HALFTONE
                        // smoothing to blend the edges.
                        let start = state.loading_angle as f64;
                        let steps = 45i32;
                        let ss = 4i32;
                        let size = r * 2;
                        let mem_w = size * ss;
                        let sidebar = HBRUSH(state.brush_sidebar as *mut core::ffi::c_void);
                        let spinner = HGDIOBJ(state.brush_spinner as *mut core::ffi::c_void);
                        unsafe {
                            let _ = FillRect(dc, &rc, sidebar);
                        }
                        let mem_dc = unsafe { CreateCompatibleDC(dc) };
                        let mut drew = false;
                        if !mem_dc.0.is_null() {
                            unsafe {
                                let bmp = CreateCompatibleBitmap(dc, mem_w, mem_w);
                                if !bmp.0.is_null() {
                                    let prev_bmp = SelectObject(mem_dc, HGDIOBJ(bmp.0));
                                    let mem_rect = windows::Win32::Foundation::RECT {
                                        left: 0,
                                        top: 0,
                                        right: mem_w,
                                        bottom: mem_w,
                                    };
                                    let _ = FillRect(mem_dc, &mem_rect, sidebar);
                                    let mc = r * ss;
                                    let mi = inner * ss;
                                    let mut pts: Vec<POINT> =
                                        Vec::with_capacity((steps * 2 + 2) as usize);
                                    for i in 0..=steps {
                                        let a = (start + i as f64 * 6.0).to_radians();
                                        pts.push(POINT {
                                            x: (mc as f64 + a.cos() * mc as f64) as i32,
                                            y: (mc as f64 + a.sin() * mc as f64) as i32,
                                        });
                                    }
                                    for i in (0..=steps).rev() {
                                        let a = (start + i as f64 * 6.0).to_radians();
                                        pts.push(POINT {
                                            x: (mc as f64 + a.cos() * mi as f64) as i32,
                                            y: (mc as f64 + a.sin() * mi as f64) as i32,
                                        });
                                    }
                                    let prev_brush = SelectObject(mem_dc, spinner);
                                    let prev_pen = SelectObject(mem_dc, GetStockObject(NULL_PEN));
                                    let _ = Polygon(mem_dc, &pts);
                                    let _ = SelectObject(mem_dc, prev_pen);
                                    let _ = SelectObject(mem_dc, prev_brush);
                                    let _ = SetStretchBltMode(dc, HALFTONE);
                                    let _ = StretchBlt(
                                        dc, cx - r, cy - r, size, size, mem_dc, 0, 0, mem_w,
                                        mem_w, SRCCOPY,
                                    );
                                    drew = true;
                                    let _ = SelectObject(mem_dc, prev_bmp);
                                    let _ = DeleteObject(HGDIOBJ(bmp.0));
                                }
                                let _ = DeleteDC(mem_dc);
                            }
                        }
                        if !drew {
                            // Fallback: direct aliased polygon on the screen DC.
                            let mut pts: Vec<POINT> = Vec::with_capacity((steps * 2 + 2) as usize);
                            for i in 0..=steps {
                                let a = (start + i as f64 * 6.0).to_radians();
                                pts.push(POINT {
                                    x: (cx as f64 + a.cos() * r as f64) as i32,
                                    y: (cy as f64 + a.sin() * r as f64) as i32,
                                });
                            }
                            for i in (0..=steps).rev() {
                                let a = (start + i as f64 * 6.0).to_radians();
                                pts.push(POINT {
                                    x: (cx as f64 + a.cos() * inner as f64) as i32,
                                    y: (cy as f64 + a.sin() * inner as f64) as i32,
                                });
                            }
                            unsafe {
                                let prev_brush = SelectObject(dc, spinner);
                                let prev_pen = SelectObject(dc, GetStockObject(NULL_PEN));
                                let _ = Polygon(dc, &pts);
                                let _ = SelectObject(dc, prev_pen);
                                let _ = SelectObject(dc, prev_brush);
                            }
                        }
                        // "Loading editor…" label drawn in the same pass,
                        // below the ring: a separate STATIC control here
                        // loses the z-order fight against the WebView2
                        // surface and never shows.
                        unsafe {
                            let _ = SetBkMode(dc, TRANSPARENT);
                            let _ = SetTextColor(
                                dc,
                                windows::Win32::Foundation::COLORREF(if state.dark {
                                    0x00B8_A898
                                } else {
                                    0x0055_5555
                                }),
                            );
                            let prev_font = SelectObject(
                                dc,
                                HGDIOBJ(state.font as *mut core::ffi::c_void),
                            );
                            let mut label: Vec<u16> =
                                "Loading editor…".encode_utf16().collect();
                            let mut trect = windows::Win32::Foundation::RECT {
                                left: cx - 160,
                                top: cy + 30,
                                right: cx + 160,
                                bottom: cy + 52,
                            };
                            let _ = DrawTextW(
                                dc,
                                &mut label,
                                &mut trect,
                                DT_CENTER | DT_SINGLELINE,
                            );
                            let _ = SelectObject(dc, prev_font);
                        }
                    }
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                let Some(state) = editor_state(hwnd) else {
                    return DefWindowProcW(hwnd, msg, wparam, lparam);
                };
                let id = (wparam.0 & 0xFFFF) as i32;
                let code = (wparam.0 >> 16) as u32;
                match id {
                    IDC_FILELIST if code == 1 => {
                        let list = GetDlgItem(hwnd, IDC_FILELIST).unwrap_or_default();
                        let index = SendMessageW(list, 0x0188, WPARAM(0), LPARAM(0)).0 as i32;
                        tracing::info!(code, index, "editor: list selection changed");
                        if index >= 0 {
                            if let Some(relative) = state.files.get(index as usize).cloned() {
                                editor_load_file(hwnd, state, &relative);
                            }
                        }
                    }
                    IDC_EDIT if code == 0x0300 => {
                        if !state.loading && !state.dirty {
                            state.dirty = true;
                            editor_set_status(
                                hwnd,
                                "Unsaved changes — Save writes the file. Save and Restart applies saved files.",
                            );
                        }
                    }
                    IDC_NEWFILE => {
                        let name_edit = GetDlgItem(hwnd, IDC_NAMEEDIT).unwrap_or_default();
                        let name = read_edit_text(name_edit.0 as usize);
                        editor_create_file(hwnd, state, &name);
                    }
                    IDC_RENAMEFILE => {
                        let Some(current) = state.current.clone() else {
                            editor_set_status(hwnd, "Open a file first");
                            return LRESULT(0);
                        };
                        let name_edit = GetDlgItem(hwnd, IDC_NAMEEDIT).unwrap_or_default();
                        let name = read_edit_text(name_edit.0 as usize);
                        editor_rename_file(hwnd, state, &current, &name);
                    }
                    IDC_DELETEFILE => {
                        let Some(current) = state.current.clone() else {
                            editor_set_status(hwnd, "Open a file first");
                            return LRESULT(0);
                        };
                        let prompt = format!(
                            "This permanently deletes {} from the experience folder. This can't be undone.\n\nClick OK to delete it.",
                            current.display()
                        );
                        if editor_confirm_native(hwnd, "Delete file?", &prompt) {
                            editor_delete_current(hwnd, state);
                        }
                    }
                    IDC_SAVE => {
                        if editor_save_current(hwnd, state, None) {
                            editor_send_saved(state);
                        }
                    }
                    IDC_RUN => {
                        // Save and Restart: save first; abort (status
                        // already set) when there is nothing to save,
                        // the file is binary, or the write fails.
                        if editor_save_current(hwnd, state, None) {
                            editor_send_saved(state);
                            editor_request_restart(state);
                            editor_set_status(hwnd, "Saved — restarting experience…");
                        }
                    }
                    IDC_CLOSE => {
                        // Route through WM_CLOSE so web mode runs the
                        // page discard prompt and native mode asks
                        // when there are unsaved changes.
                        let _ = PostMessageW(hwnd, 0x0010, WPARAM(0), LPARAM(0));
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
                if let Some(state) = editor_state(hwnd) {
                    let dc = windows::Win32::Graphics::Gdi::HDC(lparam.0 as *mut core::ffi::c_void);
                    let _ = SetBkColor(dc, if state.dark { COLORREF(0x0029_1D1E) } else { COLORREF(0x00FF_FFFF) });
                    let _ = SetTextColor(dc, if state.dark { COLORREF(0x00E8_E2E2) } else { COLORREF(0x001F_1F1F) });
                    return LRESULT(state.brush_edit as isize);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_CTLCOLORSTATIC => {
                let dc = windows::Win32::Graphics::Gdi::HDC(lparam.0 as *mut core::ffi::c_void);
                let _ = SetBkColor(dc, COLORREF(0x0022_170F));
                let _ = SetTextColor(dc, COLORREF(0x00B8_A898));
                if let Some(state) = editor_state(hwnd) {
                    let label = GetDlgItem(hwnd, IDC_LOADINGTEXT).unwrap_or_default();
                    if !label.0.is_null() && label.0 == lparam.0 as *mut core::ffi::c_void {
                        let _ = SetBkColor(dc, if state.dark { COLORREF(0x001B_1610) } else { COLORREF(0x00F3_F3F3) });
                        let _ = SetTextColor(dc, if state.dark { COLORREF(0x00B8_A898) } else { COLORREF(0x0055_5555) });
                        return LRESULT(state.brush_sidebar as isize);
                    }
                    let _ = SetBkColor(dc, if state.dark { COLORREF(0x0029_1D1E) } else { COLORREF(0x00FF_FFFF) });
                    let _ = SetTextColor(dc, if state.dark { COLORREF(0x00B8_A898) } else { COLORREF(0x0055_5555) });
                    return LRESULT(state.brush_edit as isize);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            0x0005 => {
                // WM_SIZE: resize webview + loading overlay to client.
                use windows::Win32::Foundation::RECT;
                use windows::Win32::UI::WindowsAndMessaging::{
                    GetClientRect, SetWindowPos, HWND_TOP, SWP_NOACTIVATE,
                };
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                let w = (rect.right - rect.left).max(1);
                let h = (rect.bottom - rect.top).max(1);
                if let Some(state) = editor_state(hwnd) {
                    if let Some(web) = state.web.as_ref() {
                        webedit::set_bounds(web.controller_raw, 0, 0, w, h);
                    }
                    if state.web_loading {
                        let spin = GetDlgItem(hwnd, IDC_LOADING).unwrap_or_default();
                        if !spin.0.is_null() {
                            let _ = SetWindowPos(spin, HWND_TOP, 0, 0, w, h, SWP_NOACTIVATE);
                        }
                        let label = GetDlgItem(hwnd, IDC_LOADINGTEXT).unwrap_or_default();
                        if !label.0.is_null() {
                            let _ = SetWindowPos(
                                label,
                                HWND_TOP,
                                (w - 240) / 2,
                                h / 2 + 38,
                                240,
                                24,
                                SWP_NOACTIVATE,
                            );
                        }
                    }
                }
                LRESULT(0)
            }
            0x0113 => {
                // WM_TIMER (500ms): refresh the console pane tail.
                if wparam.0 == 1 {
                    if let Some(state) = editor_state(hwnd) {
                        let push = if let Ok(slot) = LAUNCHER_THEME_PUSH.lock() {
                            Some((slot.0, slot.1.clone()))
                        } else {
                            None
                        };
                        if let Some((seq, mode)) = push {
                            if seq > state.theme_push_seen && !mode.is_empty() {
                                state.theme_push_seen = seq;
                                if mode != state.theme_mode {
                                    state.theme_mode = mode;
                                    let dark = match state.theme_mode.as_str() {
                                        "dark" => true,
                                        "light" => false,
                                        _ => windows_system_dark(),
                                    };
                                    editor_apply_theme(hwnd, state, dark);
                                }
                            }
                        }
                        editor_refresh_console(hwnd, state);
                        editor_drain_web_messages(hwnd, state);
                    }
                } else if wparam.0 == 2 {
                    if let Some(state) = editor_state(hwnd) {
                        if state.web_loading {
                            state.loading_angle = (state.loading_angle + 4) % 360;
                            let spin = GetDlgItem(hwnd, IDC_LOADING).unwrap_or_default();
                            if !spin.0.is_null() {
                                let _ = windows::Win32::Graphics::Gdi::InvalidateRect(
                                    spin, None, false,
                                );
                            }
                        }
                    }
                }
                LRESULT(0)
            }
            0x001A => {
                // WM_SETTINGCHANGE: Windows theme toggled; in System
                // mode follow it live.
                if let Some(state) = editor_state(hwnd) {
                    if state.theme_mode == "system" {
                        let is_theme = unsafe {
                            let mut p = lparam.0 as *const u16;
                            let mut s = String::new();
                            while *p != 0 {
                                s.push(char::from_u32(*p as u32).unwrap_or('?'));
                                p = p.add(1);
                            }
                            s == "ImmersiveColorSet"
                        };
                        if is_theme {
                            let dark = windows_system_dark();
                            if dark != state.dark {
                                editor_apply_theme(hwnd, state, dark);
                            }
                        }
                    }
                }
                // Pass through to DefWindowProc so default system-
                // settings handling (including frame refresh) runs.
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            0x0010 => {
                // WM_CLOSE
                match editor_state(hwnd) {
                    Some(state) if state.web.is_some() => {
                        // The page runs the same dirty-check discard
                        // prompt as its Cancel button, then posts
                        // cancel (or stays open).
                        let raw = state.web.as_ref().map(|w| w.webview_raw);
                        if let Some(raw) = raw {
                            let _ = webedit::eval_js(
                                raw,
                                "if (window.fluidosCloseRequest) { window.fluidosCloseRequest(); }",
                            );
                        }
                    }
                    Some(state) => {
                        if state.dirty {
                            let file = state
                                .current
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_default();
                            let prompt = format!(
                                "{file} has unsaved changes. Closing the editor will discard them.\n\nClick OK to discard and close."
                            );
                            if editor_confirm_native(
                                hwnd,
                                "Discard unsaved changes?",
                                &prompt,
                            ) {
                                let _ = DestroyWindow(hwnd);
                            }
                        } else {
                            let _ = DestroyWindow(hwnd);
                        }
                    }
                    None => {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                LRESULT(0)
            }
            0x0002 => {
                // WM_DESTROY: notify supervisor, reclaim state, quit thread loop.
                if let Some(state) = editor_state(hwnd) {
                    if let Ok(mut slot) = PENDING_EDITOR_CLOSED.lock() {
                        *slot = Some(state.root.clone());
                    }
                    if state.launcher_hwnd != 0 {
                        let launcher = windows::Win32::Foundation::HWND(
                            state.launcher_hwnd as *mut core::ffi::c_void,
                        );
                        let _ = PostMessageW(
                            launcher,
                            APP_MESSAGE,
                            WPARAM(APP_CODE_EDITOR_CLOSED as usize),
                            LPARAM(0),
                        );
                    }
                    if let Some(web) = state.web.as_ref() {
                        webedit::shutdown(web.controller_raw, web.webview_raw);
                    }
                    let ptr = state as *mut EditorState;
                    drop(Box::from_raw(ptr));
                }
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

// ---------------------------------------------------------------------------
// Entry
// ---------------------------------------------------------------------------

/// Register the "FluidOS" AppUserModelId in HKCU so WinRT toasts from
/// experience children attribute correctly. This runs in the supervisor
/// (Medium integrity): sandbox children are Low and cannot write HKCU,
/// which is why toast_show alone could never register the id.
fn register_toast_aumid() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Registry::{
            RegCloseKey, RegCreateKeyW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, REG_DWORD, REG_SZ,
        };
        use windows_core::{w, PCWSTR};
        let mut key = HKEY(std::ptr::null_mut());
        let rc = RegCreateKeyW(
            HKEY_CURRENT_USER,
            w!(r"Software\Classes\AppUserModelId\FluidOS"),
            &mut key,
        );
        if rc.is_err() {
            tracing::warn!(code = rc.0, "toast AUMID registration: create key failed");
            return;
        }
        let set_string = |name: &str, value: &str| {
            let name_wide = wide(name);
            let value_wide = wide(value);
            let bytes = std::slice::from_raw_parts(
                value_wide.as_ptr() as *const u8,
                value_wide.len() * 2,
            );
            RegSetValueExW(
                key,
                PCWSTR(name_wide.as_ptr()),
                0,
                REG_SZ,
                Some(bytes),
            )
        };
        let rc = set_string("DisplayName", "FluidOS");
        if rc.is_err() {
            tracing::warn!(code = rc.0, "toast AUMID registration: DisplayName failed");
        }
        let one = 1u32.to_le_bytes();
        let rc = RegSetValueExW(key, w!("ShowInSettings"), 0, REG_DWORD, Some(&one));
        if rc.is_err() {
            tracing::warn!(code = rc.0, "toast AUMID registration: ShowInSettings failed");
        }
        let _ = RegCloseKey(key);
        tracing::info!("toast AUMID registered (HKCU Software\\Classes\\AppUserModelId\\FluidOS)");
    }
    #[cfg(not(windows))]
    {}
}

fn run() -> CoreResult<()> {
    // Per-monitor-v2 DPI awareness before any window exists, so the
    // launcher/editor render sharply instead of being bitmap-stretched.
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::HiDpi::{
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config_path = PathBuf::from("engine.json");
    let mut experience_path: Option<PathBuf> = None;
    let mut runtime_path: Option<PathBuf> = None;
    let mut pipe_name: Option<String> = None;
    let mut ipc_token: Option<String> = None;
    let mut autostart_hidden = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--autostart" => {
                autostart_hidden = true;
                i += 1;
            }
            "--config" if i + 1 < args.len() => {
                config_path = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--experience" if i + 1 < args.len() => {
                experience_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--runtime" if i + 1 < args.len() => {
                runtime_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--pipe" if i + 1 < args.len() => {
                pipe_name = Some(args[i + 1].clone());
                i += 2;
            }
            "--token" if i + 1 < args.len() => {
                ipc_token = Some(args[i + 1].clone());
                i += 2;
            }
            other => {
                let candidate = PathBuf::from(other);
                let is_js = candidate
                    .extension()
                    .map(|ext| ext == "js" || ext == "mjs")
                    .unwrap_or(false);
                if candidate.is_dir() || is_js {
                    experience_path = Some(candidate);
                } else {
                    config_path = candidate;
                }
                i += 1;
            }
        }
    }

    let config = EngineConfig::load_or_default(&config_path)?;
    // App settings (next to the exe) may redirect the data root;
    // applies from this start on (the Settings field says restart).
    let settings = AppSettings::load_or_default(&AppSettings::path_next_to_exe());
    let config_root = resolve_data_root(&config);
    let data_root = settings.effective_data_root(&config_root, &exe_dir());
    if runtime_path.is_none() {
        // Direct mode shares the supervisor's storage root in-process.
        // Runtime children receive it via their spawn environment instead.
        std::env::set_var("FLUIDOS_DATA_DIR", &data_root);
    }
    if runtime_path.is_some() {
        // Runtime children log to stdout: the supervisor pipes it into
        // data/<experience>/supervisor.log. The GUI subsystem does not
        // affect piped handles, so capture keeps working with no console.
        engine_core::init_logging(&config.log_level);
    } else {
        // Supervisor / direct modes: no console window (GUI subsystem), so
        // the process's own log lines go to a file instead of stdout.
        engine_core::init_logging_to_file(
            &config.log_level,
            &data_root.join("supervisor.log"),
        );
        register_toast_aumid();
    }

    if let Some(path) = runtime_path {
        let pipe = pipe_name.unwrap_or_default();
        return run_runtime(path, pipe, ipc_token.unwrap_or_default());
    }

    tracing::info!(config = %config_path.display(), "fluidos starting");
    tracing::info!(experiences_dir = %config.experiences_dir.display(), "config loaded");

    if let Some(exp) = &experience_path {
        // Legacy direct mode (Build 2 style, in-process).
        engine_win::set_drop_script_handler(Some(Box::new(|path: PathBuf| {
            match engine_script::run_dropped(&path) {
                Ok(()) => tracing::info!(file = %path.display(), "dropped script started"),
                Err(e) => tracing::error!(file = %path.display(), error = %e, "dropped script failed"),
            }
        })));
        match engine_script::run_dropped(exp) {
            Ok(()) => tracing::info!(experience = %exp.display(), "startup experience running"),
            Err(e) => tracing::error!(experience = %exp.display(), error = %e, "startup experience failed"),
        }
        let options = WindowOptions::default();
        let commands = vec![
            DrawCommand::Clear(Color::new(24, 28, 38, 255)),
            DrawCommand::FillRoundedRectangle {
                x: 32.0,
                y: 32.0,
                width: 640.0,
                height: 120.0,
                radius: 18.0,
                color: Color::new(255, 122, 26, 255),
            },
            DrawCommand::Text {
                content: "Drag a JS file or experience folder onto this window".to_string(),
                x: 56.0,
                y: 72.0,
                width: 600.0,
                height: 36.0,
                size: 24.0,
                color: Color::WHITE,
            },
            DrawCommand::Text {
                content: "Direct mode: scripts run inside this process. Close this window to exit.".to_string(),
                x: 56.0,
                y: 178.0,
                width: 700.0,
                height: 56.0,
                size: 15.0,
                color: Color::new(203, 213, 225, 255),
            },
        ];
        engine_win::run_app(&options, commands)?;
        return Ok(());
    }

    run_supervisor(&config, &data_root, autostart_hidden)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "fluidos-host-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copy_dir_all_skips_top_level_data() {
        let root = temp_dir("copy");
        let src = root.join("exp");
        std::fs::create_dir_all(src.join("data")).unwrap();
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("main.js"), "// main").unwrap();
        std::fs::write(src.join("data").join("storage.json"), "{}").unwrap();
        std::fs::write(src.join("sub").join("asset.txt"), "asset").unwrap();
        let dst = root.join("installed");
        copy_dir_all(&src, &dst).unwrap();
        assert!(dst.join("main.js").exists());
        assert!(dst.join("sub").join("asset.txt").exists());
        assert!(!dst.join("data").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn experience_name_defaults_and_manifest_override() {
        let root = temp_dir("names");
        let folder = root.join("plain-folder");
        std::fs::create_dir_all(&folder).unwrap();
        assert_eq!(experience_name(&folder), "plain-folder");
        std::fs::write(
            folder.join("experience.json"),
            r#"{"name":"Fancy Name"}"#,
        )
        .unwrap();
        assert_eq!(experience_name(&folder), "Fancy Name");
        let file = root.join("loose-script.js");
        std::fs::write(&file, "// hi").unwrap();
        assert_eq!(experience_name(&file), "loose-script");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sanitize_name_maps_unsafe_chars() {
        assert_eq!(sanitize_name("my exp!"), "my-exp-");
        assert_eq!(sanitize_name(""), "experience");
    }

    #[test]
    fn effective_sandboxed_toggle_precedence() {
        let owned = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Absent both entries: Settings default applies.
        assert!(effective_sandboxed(&owned(&[]), true));
        assert!(!effective_sandboxed(&owned(&[]), false));
        // Explicit entries win over the default, either way.
        assert!(!effective_sandboxed(&owned(&["sandbox-off"]), true));
        assert!(effective_sandboxed(&owned(&["sandbox"]), false));
        // Unrelated entries do not affect the decision.
        assert!(effective_sandboxed(&owned(&["files", "write"]), true));
    }
}

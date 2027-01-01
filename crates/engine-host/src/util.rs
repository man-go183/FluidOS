// Split from main.rs — shared crate items are imported via `use super::*`.
use super::*;

pub(crate) fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Data root from config: absolute `data_dir` as-is, relative to the exe dir.
/// Single root for supervisor.log, per-experience logs/permissions/storage,
/// and recents.json.
pub(crate) fn resolve_data_root(config: &EngineConfig) -> PathBuf {
    if config.data_dir.is_absolute() {
        config.data_dir.clone()
    } else {
        exe_dir().join(&config.data_dir)
    }
}

/// Rotate a log file at 1 MiB: `<name>.log` -> `<name>.log.1` (replacing
/// any previous `.1`). Called before appends in the supervisor.
pub(crate) fn rotate_log_if_large(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > 1_000_000 {
            let rotated = path.with_extension("log.1");
            let _ = std::fs::rename(path, rotated);
        }
    }
}

/// Per-launch IPC token: the runtime must present it in its HELLO line
/// before the supervisor accepts its heartbeats.
pub(crate) fn make_ipc_token(counter: u64) -> String {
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
pub(crate) fn read_edit_text(hwnd_usize: usize) -> String {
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


pub(crate) fn sanitize_name(raw: &str) -> String {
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

pub(crate) fn experience_name(path: &Path) -> String {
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

pub(crate) fn manifest_name(folder: &Path) -> Option<String> {
    let text = std::fs::read_to_string(folder.join("experience.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get("name")?.as_str().map(str::to_string)
}

/// Resolve an experience path (folder or single file) to its entry
/// script (manifest main/entry/script for folders, default main.js).
pub(crate) fn entry_script_path(path: &Path) -> PathBuf {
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
pub(crate) fn entry_script_declares_headless(path: &Path) -> bool {
    std::fs::read_to_string(entry_script_path(path))
        .map(|src| src.contains("Engine.setAlive"))
        .unwrap_or(false)
}

/// True if `needle` occurs in `src` not immediately followed by an
/// identifier character (so "system.screen" doesn't match
/// "system.screenshot", "Engine.fetch" doesn't match "Engine.fetchX").
pub(crate) fn text_contains_call(src: &str, needle: &str) -> bool {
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
pub(crate) fn scan_requested_capabilities(script_path: &Path) -> Vec<String> {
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
        ("openApp", "shell"),
        ("openWith", "shell"),
        ("findApp", "shell"),
        ("listInstalledApps", "shell"),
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
        ("readBytes", "files"),
        ("writeBytes", "files"),
        ("deleteFile", "files"),
        ("copyFile", "files"),
        ("moveFile", "files"),
        ("renameFile", "files"),
        ("createFolder", "files"),
        ("deleteFolder", "files"),
        ("fileInfo", "files"),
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
    let aliases = system_alias_names(&src);
    for (method, cap) in SYSTEM_METHODS {
        for prefix in &aliases {
            if text_contains_call(&src, &format!("{prefix}.{method}")) {
                add(cap);
                break;
            }
        }
    }
    caps.iter().map(|c| c.to_string()).collect()
}

/// Identifiers assigned `Engine.system` (e.g. `const S = Engine.system`),
/// so `S.battery()` is detected alongside `Engine.system.battery()`.
fn system_alias_names(src: &str) -> Vec<String> {
    let mut names = vec!["system".to_string()];
    for (i, _) in src.match_indices("Engine.system") {
        let before = &src[..i];
        let bytes = before.as_bytes();
        let mut p = bytes.len();
        while p > 0 && (bytes[p - 1] as char).is_whitespace() {
            p -= 1;
        }
        if p == 0 || bytes[p - 1] != b'=' {
            continue;
        }
        p -= 1;
        while p > 0 && (bytes[p - 1] as char).is_whitespace() {
            p -= 1;
        }
        let end = p;
        let mut start = p;
        while start > 0
            && (bytes[start - 1].is_ascii_alphanumeric()
                || bytes[start - 1] == b'_'
                || bytes[start - 1] == b'$')
        {
            start -= 1;
        }
        if start == end {
            continue;
        }
        let ident = &before[start..end];
        if ident == "const" || ident == "let" || ident == "var" {
            continue;
        }
        if !names.iter().any(|n| n == ident) {
            names.push(ident.to_string());
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_system_aliases() {
        let src = "const S = Engine.system;\nS.battery();\nEngine.system.volume();\n";
        let names = system_alias_names(src);
        assert!(names.iter().any(|n| n == "S"));
        assert!(names.iter().any(|n| n == "system"));
    }

    #[test]
    fn detects_new_file_and_app_calls() {
        let dir = std::env::temp_dir().join(format!("fluidos-scan-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("scan.js");
        std::fs::write(
            &path,
            "const S = Engine.system;\nS.writeBytes('a.bin', [1]);\nS.openApp('notepad');\nS.listInstalledApps();\n",
        )
        .unwrap();
        let caps = scan_requested_capabilities(&path);
        assert!(caps.contains(&"files".to_string()));
        assert!(caps.contains(&"shell".to_string()));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }
}


pub(crate) fn next_ladder(cur: u64, ladder: &[u64]) -> u64 {
    ladder.iter().copied().find(|v| *v > cur).unwrap_or(ladder[0])
}

pub(crate) fn fmt_mb(mb: u64) -> String {
    if mb >= 1024 && mb % 1024 == 0 {
        format!("{} GB", mb / 1024)
    } else {
        format!("{mb} MB")
    }
}

pub(crate) fn fmt_cores(x100: u64) -> String {
    match x100 {
        50 => "0.5 core".to_string(),
        100 => "1 core".to_string(),
        _ => format!("{} cores", x100 / 100),
    }
}

/// Logical processor count for CPU-rate conversion (Job CPU rate is
/// a percentage of TOTAL cpu; presets are expressed in cores).
pub(crate) fn logical_cores() -> u64 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u64)
        .unwrap_or(1)
        .max(1)
}

/// Effective CPU quota (hundredths of a core) for an experience:
/// per-experience preset clamped by the global ceiling; the result
/// never exceeds the preset ladder maximum or the machine size.
pub(crate) fn effective_cpu_x100(per_exp: Option<u64>, ceiling_x100: u64) -> u64 {
    let v = per_exp.unwrap_or(200).min(ceiling_x100.max(50)).max(50);
    v.min(CPU_X100_LADDER[CPU_X100_LADDER.len() - 1])
}

/// Effective disk quota (MiB) for an experience: per-experience
/// preset clamped by the global ceiling (1 GiB max).
pub(crate) fn effective_disk_mb(per_exp: Option<u64>, ceiling_mb: u64) -> u64 {
    per_exp
        .unwrap_or(256)
        .min(ceiling_mb.max(64))
        .clamp(64, DISK_MB_LADDER[DISK_MB_LADDER.len() - 1])
}

/// Recursive byte size of a directory tree (0 when missing).
pub(crate) fn dir_size_bytes(root: &Path) -> u64 {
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
pub(crate) fn copy_dir_all(src: &Path, dst: &Path) -> Result<(), String> {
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

pub(crate) fn downloads_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.is_empty() {
            return PathBuf::from(profile).join("Downloads");
        }
    }
    exe_dir().join("Downloads")
}

pub(crate) fn crc32(data: &[u8]) -> u32 {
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

pub(crate) fn collect_dir_files(root: &Path, arc_root: &str, out: &mut Vec<(String, PathBuf)>) {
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
pub(crate) fn collect_exp_files(data_root: &Path, entry: &ExpEntry, out: &mut Vec<(String, PathBuf)>) {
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
pub(crate) fn write_stored_zip(path: &Path, files: &[(String, PathBuf)]) -> Result<(), String> {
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

pub(crate) fn scan_entries(dir: &Path) -> Vec<ExpEntry> {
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
pub(crate) fn effective_sandboxed(toggles: &[String], settings_default_restricted: bool) -> bool {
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
pub(crate) fn confirm_sandbox_off() -> bool {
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
pub(crate) fn confirm_sandbox_off() -> bool {
    true
}


pub(crate) fn fmt_trim1(v: f64) -> String {
    let s = format!("{v:.1}");
    s.strip_suffix(".0").map(|x| x.to_string()).unwrap_or(s)
}

pub(crate) fn exp_initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "?".to_string())
}

pub(crate) fn windows_system_dark() -> bool {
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
pub(crate) fn apply_titlebar_theme(hwnd: windows::Win32::Foundation::HWND, dark: bool) {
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


/// Register the "FluidOS" AppUserModelId in HKCU so WinRT toasts from
/// experience children attribute correctly. This runs in the supervisor
/// (Medium integrity): sandbox children are Low and cannot write HKCU,
/// which is why toast_show alone could never register the id.
pub(crate) fn register_toast_aumid() {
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

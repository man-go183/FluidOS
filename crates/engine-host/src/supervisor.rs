// Split from main.rs — shared crate items are imported via `use super::*`.
use super::*;

pub(crate) struct Supervisor {
    pub(crate) experiences_dir: PathBuf,
    pub(crate) exe_dir: PathBuf,
    pub(crate) data_root: PathBuf,
    pub(crate) entries: Vec<ExpEntry>,
    pub(crate) running: Vec<Running>,
    pub(crate) tx: Sender<ChildEvent>,
    pub(crate) rx: Receiver<ChildEvent>,
    pub(crate) selected: Option<usize>,
    pub(crate) query: String,
    pub(crate) delete_armed: Option<String>,
    pub(crate) status: String,
    /// Theme changed: Slint timer applies titlebar theme on next tick.
    pub(crate) theme_dirty: bool,
    pub(crate) counter: u64,
    pub(crate) open_editors: Vec<PathBuf>,
    pub(crate) settings: AppSettings,
    pub(crate) settings_path: PathBuf,
    /// Pasted-script text supplied by the Slint UI.
    pub(crate) paste_override: String,
    /// Experiences marked "Launch at startup" (explicit; default none).
    pub(crate) startup_names: Vec<String>,
    /// Permissions panel: false = show only scan-requested chips,
    /// true = show all (fallback for dynamically-dispatched APIs).
    pub(crate) show_all_caps: bool,
    /// Static-scan cache for the selected entry script.
    pub(crate) scan_cache_path: PathBuf,
    pub(crate) scan_cache_mtime: Option<std::time::SystemTime>,
    pub(crate) scan_cache_caps: Vec<String>,
    /// In-flight inter-experience requests by supervisor id.
    pub(crate) ix_pending: std::collections::HashMap<u64, ix::IxPending>,
    /// Supervisor-side inter-experience request id counter.
    pub(crate) ix_seq: u64,
}

thread_local! {
    pub(crate) static SUPERVISOR: RefCell<Option<Supervisor>> = const { RefCell::new(None) };
}

pub(crate) const CAPABILITIES: [(&str, &str); 20] = [
    ("battery", "Battery"),
    ("volume", "Volume"),
    ("media", "Media keys"),
    ("clipboard", "Clipboard"),
    ("stats", "CPU/RAM/disk"),
    ("notify", "Notifications"),
    ("screenshot", "Screenshot"),
    ("shell", "Open apps & links"),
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
pub(crate) const FETCH_MB_LADDER: [u64; 4] = [1, 5, 10, 25];
pub(crate) const DOWNLOAD_MB_LADDER: [u64; 5] = [100, 500, 1024, 5120, 20480];
/// CPU quota ladder in hundredths of a core (50 = 0.5 core ... 400 =
/// 4 cores, the hard ceiling). Preset cycle only — no free numbers.
pub(crate) const CPU_X100_LADDER: [u64; 4] = [50, 100, 200, 400];
/// Per-experience data-folder disk quota ladder (MiB); 1024 is the
/// hard ceiling.
pub(crate) const DISK_MB_LADDER: [u64; 3] = [64, 256, 1024];


impl Supervisor {
    pub(crate) fn running_by_name(&self, name: &str) -> Option<usize> {
        self.running.iter().position(|r| r.name == name)
    }

    pub(crate) fn permissions_path(&self, entry_name: &str) -> PathBuf {
        self.data_root
            .join(sanitize_name(entry_name))
            .join("permissions.json")
    }

    /// Read permissions.json in either format: legacy array of
    /// grant strings, or object {"grants":[...],"limits":{...}}.
    pub(crate) fn load_permissions_file(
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

    pub(crate) fn load_toggles(&self, entry_name: &str) -> Vec<String> {
        self.load_permissions_file(entry_name).0
    }

    /// Explicit denies in permissions.json (object form "denies" array).
    /// Used by the headless toggle: declared-but-denied must differ from
    /// never-touched (which defaults on when the entry declares it).
    pub(crate) fn load_denies(&self, entry_name: &str) -> Vec<String> {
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

    pub(crate) fn load_limits(
        &self,
        entry_name: &str,
    ) -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
        self.load_permissions_file(entry_name).1
    }

    pub(crate) fn write_permissions_file(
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

    pub(crate) fn save_toggles(&self, entry_name: &str, toggles: &[String]) -> Option<()> {
        let limits = self.load_limits(entry_name);
        let denies = self.load_denies(entry_name);
        self.write_permissions_file(entry_name, toggles, limits, &denies)
    }

    pub(crate) fn save_limits(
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
    pub(crate) fn requested_capabilities(&mut self, entry: &ExpEntry) -> Vec<String> {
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
    pub(crate) fn headless_effective_host(&self, entry: &ExpEntry) -> bool {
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

    pub(crate) fn save_headless_toggle(&self, entry_name: &str, on: bool) -> Option<()> {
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

    pub(crate) fn cycle_exp_limit(&mut self, entry: usize, kind: u8) {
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
    }

    pub(crate) fn toggle_permission(&mut self, entry: usize, cap_index: usize) {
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
    }

    /// Flip the "write" pseudo-toggle. Only consulted while the
    /// sandbox is OFF (see engine-script require_write_allowed);
    /// sandboxed writes are confined by the sandbox itself.
    pub(crate) fn toggle_write(&mut self, entry: usize) {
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
    }

    /// Flip the per-experience sandbox mode. Turning OFF asks for
    /// explicit confirmation; the change applies on next launch
    /// (the token is chosen at spawn time).
    pub(crate) fn toggle_sandbox(&mut self, entry: usize) {
        let Some(entry_data) = self.entries.get(entry).cloned() else {
            return;
        };
        let mut toggles = self.load_toggles(&entry_data.name);
        let now_sandboxed =
            effective_sandboxed(&toggles, self.settings.wants_restricted_sandbox());
        if now_sandboxed {
            if !confirm_sandbox_off() {
                self.status = "sandbox unchanged".to_string();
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
    }

    pub(crate) fn append_log(&self, name: &str, line: &str) {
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

    pub(crate) fn recents_path(&self) -> PathBuf {
        self.data_root.join("recents.json")
    }

    pub(crate) fn load_recents(&self) -> Vec<String> {
        std::fs::read_to_string(self.recents_path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub(crate) fn record_recent(&self, name: &str) {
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
    pub(crate) fn display_indices(&self) -> Vec<usize> {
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

    /// Install a dropped path into Experiences/ and launch the installed
    /// copy. This is the end-user install flow: dropping a folder or a
    /// single .js on the launcher makes it a permanent, listed experience
    /// (with launcher toggles and a working editor). Manual placement in
    /// Experiences/ keeps working too — such paths launch in place.
    pub(crate) fn install_and_launch(&mut self, path: PathBuf) {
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
    }

    /// Validate a dropped/picked path before installing it. Single files must
    /// be JavaScript sources; folders must be experience folders with main.js.
    fn validate_install_path(path: &Path) -> Result<(), String> {
        if path.is_dir() {
            if !path.join("main.js").is_file() {
                return Err("folders need a main.js file".to_string());
            }
            Ok(())
        } else if path.is_file() {
            let is_js = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("js") || e.eq_ignore_ascii_case("mjs"))
                .unwrap_or(false);
            if is_js {
                Ok(())
            } else {
                Err("only .js/.mjs files or experience folders can be installed".to_string())
            }
        } else {
            Err("only .js/.mjs files or experience folders can be installed".to_string())
        }
    }

    pub(crate) fn install(&self, path: &Path) -> Result<PathBuf, String> {
        Self::validate_install_path(path)?;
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

    pub(crate) fn launch(&mut self, path: PathBuf) {
        let name = experience_name(&path);
        if self.running_by_name(&name).is_some() {
            self.status = format!("{name} is already running");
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
            return;
        };
        let Some(down_handle) = make_server(&down_pipe_name) else {
            close_handle_usize(server_handle);
            self.status = format!("could not start {name}: pipe creation failed");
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
    }

    pub(crate) fn stop(&mut self, name: &str) {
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
        }
    }

    pub(crate) fn toggle_entry(&mut self, entry_index: usize) {
        let Some(entry) = self.entries.get(entry_index).cloned() else {
            return;
        };
        if self.running_by_name(&entry.name).is_some() {
            self.stop(&entry.name);
        } else {
            self.launch(entry.path.clone());
        }
    }

    pub(crate) fn open_editor(&mut self, path: PathBuf) {
        if self.open_editors.contains(&path) {
            self.status = "editor already open for this experience".to_string();
            return;
        }
        let launcher_hwnd = {
            #[cfg(windows)]
            {
                SLINT_LAUNCHER_HWND.load(std::sync::atomic::Ordering::SeqCst)
            }
            #[cfg(not(windows))]
            {
                0
            }
        };
        self.open_editors.push(path.clone());
        let data_root = self.data_root.clone();
        let prefer_web = self.settings.wants_webview2_editor();
        std::thread::spawn(move || editor_thread(path, launcher_hwnd, data_root, prefer_web));
        self.status = "editor opening...".to_string();
    }

    pub(crate) fn create_experience(&mut self) {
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
                }
                self.status = format!("created {name}");
                self.open_editor(dir);
            }
            Err(e) => {
                self.status = format!("could not create experience: {e}");
            }
        }
    }

    pub(crate) fn delete_selected(&mut self) {
        let Some(selected) = self.selected else {
            self.status = "select an experience first".to_string();
            return;
        };
        let Some(entry) = self.entries.get(selected).cloned() else {
            return;
        };
        if self.running_by_name(&entry.name).is_some() {
            self.status = format!("{} is running — stop it before deleting", entry.name);
            return;
        }
        if self.delete_armed.as_deref() != Some(entry.name.as_str()) {
            self.delete_armed = Some(entry.name.clone());
            self.status = format!("Delete {}? Click Delete again to confirm", entry.name);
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
                self.status = format!("deleted {}", entry.name);
            }
            Err(e) => {
                self.status = format!("delete failed: {e}");
            }
        }
    }

    pub(crate) fn run_pasted(&mut self, save_as: bool) {
        let text = self.paste_override.clone();
        if text.trim().is_empty() {
            self.status = "paste JavaScript in the box first".to_string();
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
                return;
            }
            self.status = "running pasted JavaScript".to_string();
            self.launch(file);
            return;
        }
    }

    pub(crate) fn on_tick(&mut self) {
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
        }
        if self.sample_profiles() {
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

    pub(crate) fn ix_now_ms() -> u64 {
        ix::ix_now_ms()
    }

    pub(crate) fn ix_folder_of(&self, index: usize) -> String {
        experience_name(&self.running[index].path)
    }

    pub(crate) fn ix_write_to(&self, instance: &str, envelope: &serde_json::Value) {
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

    pub(crate) fn ix_reject(&self, instance: &str, corr: u64, error: &str) {
        self.ix_write_to(
            instance,
            &serde_json::json!({"t": "resperr", "corr": corr, "error": error}),
        );
    }

    pub(crate) fn ix_messaging_denied(&self, folder: &str) -> bool {
        self.load_denies(folder).iter().any(|d| d == "messaging")
    }

    pub(crate) fn ix_mailbox_path(&self, folder: &str) -> PathBuf {
        ix::mailbox_path(&self.data_root, folder)
    }

    pub(crate) fn ix_mailbox_append(&self, folder: &str, envelope: serde_json::Value) -> bool {
        let path = self.ix_mailbox_path(folder);
        ix::mailbox_append(&path, folder, envelope)
    }

    pub(crate) fn ix_drain_mailbox(&mut self, instance: &str) {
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
    pub(crate) fn ix_fail_instance(&mut self, instance: &str) {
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

    pub(crate) fn handle_ix(&mut self, from_instance: &str, payload: &str) {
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

}

impl Supervisor {
    pub(crate) fn startup_path(&self) -> PathBuf {
        self.data_root.join("startup.json")
    }

    /// Persist settings; returns false (and sets status) on failure.
    pub(crate) fn persist_settings(&mut self) -> bool {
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
    pub(crate) fn toggle_startup(&mut self, entry: usize) {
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
    }

    pub(crate) fn set_autostart_toggle(&mut self) {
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
    }

    /// Sample every running process whose sample is due (~2/s).
    pub(crate) fn sample_profiles(&mut self) -> bool {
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
    pub(crate) fn capture_diagnostics(&mut self, reason: &str, only_name: Option<&str>) {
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
    }

    /// Separate log-tail export (supervisor + running/selected logs).
    pub(crate) fn export_entries_zip(&mut self, entries: &[ExpEntry], zip_name: &str, label: &str) {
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
    }

    pub(crate) fn export_exp_zip(&mut self) {
        let Some(selected) = self.selected else {
            self.status = "export: nothing selected".to_string();
            return;
        };
        let Some(entry) = self.entries.get(selected).cloned() else {
            self.status = "export: nothing selected".to_string();
            return;
        };
        let zip_name = format!("FluidOS-{}.zip", sanitize_name(&entry.name));
        self.export_entries_zip(std::slice::from_ref(&entry), &zip_name, &entry.name.clone());
    }

    pub(crate) fn export_all_zip(&mut self) {
        let entries = self.entries.clone();
        let count = entries.len();
        self.export_entries_zip(
            &entries,
            "FluidOS-all.zip",
            &format!("all {count} experiences"),
        );
    }

    pub(crate) fn export_log_tail(&mut self) {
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
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_accepts_only_js_files_and_experience_folders() {
        let dir = std::env::temp_dir().join(format!(
            "fluidos-install-validate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let js = dir.join("hello.js");
        std::fs::write(&js, "// hi").unwrap();
        assert!(Supervisor::validate_install_path(&js).is_ok());

        let mjs = dir.join("hello.MJS");
        std::fs::write(&mjs, "// hi").unwrap();
        assert!(Supervisor::validate_install_path(&mjs).is_ok());

        let json = dir.join("experience.json");
        std::fs::write(&json, "{}").unwrap();
        assert!(Supervisor::validate_install_path(&json).is_err());

        let txt = dir.join("notes.txt");
        std::fs::write(&txt, "notes").unwrap();
        assert!(Supervisor::validate_install_path(&txt).is_err());

        let folder = dir.join("my-exp");
        std::fs::create_dir_all(&folder).unwrap();
        assert!(Supervisor::validate_install_path(&folder).is_err());
        std::fs::write(folder.join("main.js"), "// entry").unwrap();
        assert!(Supervisor::validate_install_path(&folder).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

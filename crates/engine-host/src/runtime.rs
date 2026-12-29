// Split from main.rs — shared crate items are imported via `use super::*`.
use super::*;

pub(crate) fn run_supervisor(config: &EngineConfig, data_root: &Path, autostart_hidden: bool) -> CoreResult<()> {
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
            query: String::new(),
            delete_armed: None,
            status: String::new(),
            theme_dirty: false,
            counter: 0,
            open_editors: Vec::new(),
            settings,
            settings_path,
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
    run_slint_launcher(autostart_hidden)
}

// ---------------------------------------------------------------------------
// Runtime mode (one experience per process)
// ---------------------------------------------------------------------------

/// Terminate this process immediately with code 0, bypassing atexit /
/// DLL-detach cleanup. Runtime threads call this on shutdown paths:
/// plain `process::exit` was observed to stall while the main thread
/// was also exiting after window close (heartbeat silence -> the
/// supervisor's 30s hang-kill), whereas TerminateProcess cannot hang.
pub(crate) fn exit_process_zero() -> ! {
    use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
    let _ = unsafe { TerminateProcess(GetCurrentProcess(), 0) };
    std::process::exit(0);
}

pub(crate) fn run_runtime(path: PathBuf, pipe_name: String, ipc_token: String) -> CoreResult<()> {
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


// Split from main.rs — shared crate items are imported via `use super::*`.
use super::*;

/// Sync state kept beside the Slint window (status-change detection for
/// the footer toaster, data-dir field overwrite guard while typing).
#[derive(Default)]
pub(crate) struct SlintSyncState {
    pub(crate) last_status: String,
    pub(crate) last_data_dir: Option<String>,
    pub(crate) last_exps: Vec<(String, i32, bool, String, String, String, i32, String)>,
    pub(crate) last_caps: Vec<(String, String, bool)>,
}


/// Push Supervisor state into the Slint window's properties/models.
pub(crate) fn sync_slint_ui(ui: &LauncherWindow, state: &RefCell<SlintSyncState>) {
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
                if sup.show_all_caps || on || requested.iter().any(|cap| cap == id) {
                    caps.push(Cap {
                        id: (*id).into(),
                        label: (*label).into(),
                        on,
                    });
                }
            }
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
thread_local! {
    static SLINT_TRAY_WEAK: RefCell<Option<slint::Weak<FluidOSTray>>> = RefCell::new(None);
    static SLINT_LAUNCHER_WEAK: RefCell<Option<slint::Weak<LauncherWindow>>> = RefCell::new(None);
    static SLINT_LAUNCHER_VISIBLE: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

#[cfg(windows)]
pub(crate) fn slint_tray_show_launcher(initial: bool) {
    let was_visible = SLINT_LAUNCHER_VISIBLE.with(|c| c.replace(true));
    if let Some(ui) = SLINT_LAUNCHER_WEAK.with(|c| c.borrow().as_ref().and_then(|w| w.upgrade())) {
        let _ = ui.show();
        if !initial {
            tracing::info!("tray: showing launcher");
        }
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
    if let Some(tray) = SLINT_TRAY_WEAK.with(|c| c.borrow().as_ref().and_then(|w| w.upgrade())) {
        let _ = tray.show();
    }
    let _ = was_visible;
}

#[cfg(windows)]
pub(crate) fn slint_tray_hide_launcher() {
    if let Some(ui) = SLINT_LAUNCHER_WEAK.with(|c| c.borrow().as_ref().and_then(|w| w.upgrade())) {
        ui.hide();
        tracing::info!("tray close: hiding launcher to tray");
        let was_visible = SLINT_LAUNCHER_VISIBLE.with(|c| c.replace(false));
        if was_visible {
            ui.set_status_text("FluidOS hidden — tray icon or Ctrl+Alt+Space to reopen".into());
            ui.set_status_shown(true);
        }
    }
}

#[cfg(windows)]
pub(crate) fn slint_tray_toggle_launcher() {
    if SLINT_LAUNCHER_VISIBLE.with(|c| c.get()) {
        slint_tray_hide_launcher();
    } else {
        slint_tray_show_launcher(false);
    }
}

#[cfg(windows)]
pub(crate) fn slint_tray_exit() {
    tracing::info!("tray: exit selected");
    if let Some(tray) = SLINT_TRAY_WEAK.with(|c| c.borrow().as_ref().and_then(|w| w.upgrade())) {
        let _ = tray.hide();
    }
    slint_tray_hide_launcher();
    slint::quit_event_loop();
}

/// Build 4 Slint launcher path: same thread-local Supervisor, Slint owns
/// presentation, a 100 ms timer drives on_tick + state sync. Tray icon,
/// global hotkey and close-to-tray are wired on the real Slint HWND.
/// Native OS file drop support for the Slint/winit window.
/// Slint's winit backend (v1.19.1) does not wire Explorer drops into
/// `DropArea`, so subclass the HWND and handle WM_DROPFILES directly.
#[cfg(windows)]
pub(crate) type WinProcFn = unsafe extern "system" fn(
    windows::Win32::Foundation::HWND,
    u32,
    windows::Win32::Foundation::WPARAM,
    windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT;

#[cfg(windows)]
pub(crate) static SLINT_DROP_WEAK: Mutex<Option<slint::Weak<LauncherWindow>>> = Mutex::new(None);
#[cfg(windows)]
pub(crate) static SLINT_PREV_WNDPROC: Mutex<Option<WinProcFn>> = Mutex::new(None);
#[cfg(windows)]
pub(crate) static SLINT_DROP_INSTALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(windows)]
pub(crate) static SLINT_LAUNCHER_HWND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(windows)]
pub(crate) fn slint_apply_titlebar_theme(dark: bool) {
    let hwnd = SLINT_LAUNCHER_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if hwnd != 0 {
        apply_titlebar_theme(
            windows::Win32::Foundation::HWND(hwnd as *mut core::ffi::c_void),
            dark,
        );
    }
}

#[cfg(windows)]
pub(crate) fn slint_handle_app_message(code: u32) {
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
                    }
                }
            });
        });
        return LRESULT(0);
    }
    if msg == WM_HOTKEY {
        tracing::info!("tray: Ctrl+Alt+Space received");
        let _ = slint::invoke_from_event_loop(slint_tray_toggle_launcher);
        return LRESULT(0);
    }
    if msg == windows::Win32::UI::WindowsAndMessaging::WM_CLOSE {
        // Close X hides to tray directly in the WndProc: never forward to
        // winit/DefWindowProcW, which would destroy the window and exit.
        tracing::info!("tray close: WM_CLOSE received");
        let _ = slint::invoke_from_event_loop(slint_tray_hide_launcher);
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
pub(crate) fn install_slint_drop_target(ui: &LauncherWindow, weak: slint::Weak<LauncherWindow>) {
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
        // Ctrl+Alt+Space global hotkey lives on the real launcher HWND.
        use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, HOT_KEY_MODIFIERS};
        static HOTKEY_DONE: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if !HOTKEY_DONE.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let ok = RegisterHotKey(hwnd, 100, HOT_KEY_MODIFIERS(0x0001 | 0x0002), 0x20).is_ok();
            tracing::info!(ok, "slint tray: Ctrl+Alt+Space registered");
        }
        let prev = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
        if prev != 0 {
            *SLINT_PREV_WNDPROC.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(std::mem::transmute::<isize, WinProcFn>(prev));
        }
        SetWindowLongPtrW(hwnd, GWLP_WNDPROC, slint_drop_wndproc as isize);
        DragAcceptFiles(hwnd, BOOL(1));
    }
}

pub(crate) fn run_slint_launcher(autostart_hidden: bool) -> CoreResult<()> {
    let ui = LauncherWindow::new().map_err(|e| CoreError::Message(e.to_string()))?;
    let tray = FluidOSTray::new().map_err(|e| CoreError::Message(e.to_string()))?;
    let state = std::rc::Rc::new(RefCell::new(SlintSyncState::default()));
    let weak = ui.as_weak();

    #[cfg(windows)]
    {
        SLINT_LAUNCHER_WEAK.with(|c| *c.borrow_mut() = Some(weak.clone()));
        SLINT_TRAY_WEAK.with(|c| *c.borrow_mut() = Some(tray.as_weak()));
        SLINT_LAUNCHER_VISIBLE.with(|c| c.set(!autostart_hidden));
        ui.window().on_close_requested(move || {
            slint_tray_hide_launcher();
            slint::CloseRequestResponse::HideWindow
        });
        tray.on_open_fluidos(|| {
            let _ = slint::invoke_from_event_loop(|| slint_tray_show_launcher(false));
        });
        tray.on_exit_fluidos(|| {
            let _ = slint::invoke_from_event_loop(slint_tray_exit);
        });
        tray.show().map_err(|e| CoreError::Message(e.to_string()))?;
        tracing::info!("slint tray: SystemTrayIcon visible");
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
                    sup.delete_armed = None;
                    sup.status = format!("found {} experience(s)", sup.entries.len());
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
        ui.on_install_pick_file(move || {
            if let Some(path) = rfd::FileDialog::new()
                .add_filter("JavaScript", &["js", "mjs"])
                .pick_file()
            {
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
        ui.on_install_pick_folder(move || {
            if let Some(path) = rfd::FileDialog::new().pick_folder() {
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
            }
        }
    });
    sync_slint_ui(&ui, &state);

    let timer_weak = ui.as_weak();
    let timer_state = state.clone();
    let timer = slint::Timer::default();
    let mut last_titlebar_dark: Option<bool> = None;
    let mut alive_ticks: u32 = 0;
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
        let Some(ui) = timer_weak.upgrade() else { return };
        #[cfg(windows)]
        if SLINT_LAUNCHER_HWND.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            install_slint_drop_target(&ui, ui.as_weak());
        }
        #[cfg(windows)]
        {
            alive_ticks += 1;
            if alive_ticks >= 300 {
                alive_ticks = 0;
                tracing::info!(
                    visible = SLINT_LAUNCHER_VISIBLE.with(|c| c.get()),
                    "fluidos supervisor alive"
                );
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
    slint::run_event_loop().map_err(|e| CoreError::Message(e.to_string()))?;
    tracing::info!("fluidos supervisor event loop exited");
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

pub(crate) fn sync_with(weak: &slint::Weak<LauncherWindow>, state: &std::rc::Rc<RefCell<SlintSyncState>>) {
    if let Some(ui) = weak.upgrade() {
        sync_slint_ui(&ui, state);
    }
}

pub(crate) fn paste_slint_text(weak: &slint::Weak<LauncherWindow>, save_as: bool) {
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

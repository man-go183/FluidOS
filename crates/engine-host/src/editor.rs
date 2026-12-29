// Split from main.rs — shared crate items are imported via `use super::*`.
use super::*;

pub(crate) const APP_CODE_EDITOR_RUN: u32 = 1;
pub(crate) const APP_CODE_EDITOR_CLOSED: u32 = 2;
pub(crate) const APP_CODE_THEME: u32 = 3;

pub(crate) static PENDING_EDITOR_RUN: Mutex<Option<PathBuf>> = Mutex::new(None);
pub(crate) static PENDING_THEME: Mutex<Option<String>> = Mutex::new(None);
pub(crate) static PENDING_EDITOR_CLOSED: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Supervisor -> running editors theme push: (sequence, mode). The
/// editor timer polls this and applies newer sequences live, so a
/// launcher chip change reaches already-open editors.
pub(crate) static LAUNCHER_THEME_PUSH: Mutex<(u64, String)> = Mutex::new((0, String::new()));

pub(crate) fn push_theme_to_editors(mode: &str) {
    if let Ok(mut slot) = LAUNCHER_THEME_PUSH.lock() {
        slot.0 += 1;
        slot.1 = mode.to_string();
    }
}

// ---------------------------------------------------------------------------
// Built-in editor (native window on its own thread)
// ---------------------------------------------------------------------------

pub(crate) const IDC_FILELIST: i32 = 101;
pub(crate) const IDC_EDIT: i32 = 102;
pub(crate) const IDC_SAVE: i32 = 103;
pub(crate) const IDC_RUN: i32 = 104;
pub(crate) const IDC_CLOSE: i32 = 105;
pub(crate) const IDC_STATUS: i32 = 106;
pub(crate) const IDC_NAMEEDIT: i32 = 107;
pub(crate) const IDC_NEWFILE: i32 = 108;
pub(crate) const IDC_RENAMEFILE: i32 = 109;
pub(crate) const IDC_DELETEFILE: i32 = 110;
pub(crate) const IDC_CONSOLE: i32 = 111;
pub(crate) const IDC_LOADING: i32 = 112;
pub(crate) const IDC_LOADINGTEXT: i32 = 113;

pub(crate) const NEW_EXPERIENCE_TEMPLATE: &str = "// New FluidOS experience.\n// Esc is a normal key event: this script decides to close on it.\nconst w = await Engine.createWindow({ title: \"My experience\", x: 120, y: 120, width: 520, height: 300 });\nw.clear(\"#14181d\");\nw.text(\"Hello from my experience\", 32, 40, 24, \"#ffffff\");\nw.onKeyDown((ev) => { if (ev.keyCode === 27) w.close(); });\nEngine.log(\"new experience running\");\n";

pub(crate) struct EditorState {
    pub(crate) root: PathBuf,
    pub(crate) files: Vec<PathBuf>, // relative paths
    pub(crate) current: Option<PathBuf>,
    pub(crate) dirty: bool,
    pub(crate) loading: bool,
    pub(crate) font: usize,
    pub(crate) brush_edit: usize,
    pub(crate) launcher_hwnd: usize,
    pub(crate) data_root: PathBuf,
    pub(crate) rich: bool,
    /// WebView2/Monaco surface when the web editor is active.
    pub(crate) web: Option<webedit::WebEditor>,
    /// Last console tail sent to the web page (dedupe timer sends).
    pub(crate) console_sent: String,
    /// Reentrancy guard for draining page messages (sends pump).
    pub(crate) draining: bool,
    /// Sidebar-black brush for the loading overlay fill.
    pub(crate) brush_sidebar: usize,
    /// Teal brush for the loading spinner ring.
    pub(crate) brush_spinner: usize,
    /// True from window creation until the web page signals ready
    /// (or the RichEdit fallback takes over).
    pub(crate) web_loading: bool,
    /// Spinner ring rotation angle in degrees.
    pub(crate) loading_angle: u32,
    /// Normalized theme mode: system | dark | light.
    pub(crate) theme_mode: String,
    /// Effective theme (after resolving "system" against Windows).
    pub(crate) dark: bool,
    /// Last LAUNCHER_THEME_PUSH sequence this editor applied.
    pub(crate) theme_push_seen: u64,
}

pub(crate) fn collect_files(root: &Path) -> Vec<PathBuf> {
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

pub(crate) fn is_binary_file(path: &Path) -> bool {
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

pub(crate) fn editor_thread(root: PathBuf, launcher_hwnd: usize, data_root: PathBuf, prefer_web: bool) {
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

pub(crate) fn editor_send_theme(state: &EditorState) {
    editor_web_send(
        state,
        serde_json::json!({
            "type": "theme",
            "mode": state.theme_mode,
            "effective": if state.dark { "dark" } else { "light" },
        }),
    );
}

pub(crate) fn editor_apply_theme(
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

pub(crate) fn editor_hide_loading(hwnd: windows::Win32::Foundation::HWND, state: &mut EditorState) {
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

pub(crate) fn editor_set_native_visible(hwnd: windows::Win32::Foundation::HWND, visible: bool) {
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

pub(crate) fn editor_set_status(hwnd: windows::Win32::Foundation::HWND, text: &str) {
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

pub(crate) fn editor_refresh_list(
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

pub(crate) fn editor_refresh_console(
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
pub(crate) fn strip_ansi(text: &str) -> String {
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
pub(crate) fn editor_image_info(path: &Path) -> String {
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
pub(crate) fn editor_apply_run(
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
pub(crate) fn editor_highlight(edit: windows::Win32::Foundation::HWND, content: &str, dark: bool) {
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

pub(crate) fn monaco_language(path: &Path) -> &'static str {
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

pub(crate) fn editor_display_slash(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

pub(crate) fn editor_files_json(state: &EditorState) -> Vec<String> {
    state
        .files
        .iter()
        .map(|f| editor_display_slash(f))
        .collect()
}

pub(crate) fn editor_web_send(state: &EditorState, value: serde_json::Value) {
    if let Some(web) = state.web.as_ref() {
        let _ = webedit::send_message(web.webview_raw, &value);
    }
}

pub(crate) fn editor_send_files(state: &EditorState) {
    editor_web_send(
        state,
        serde_json::json!({
            "type": "files",
            "files": editor_files_json(state),
            "current": state.current.as_ref().map(|p| editor_display_slash(p)),
        }),
    );
}

pub(crate) fn editor_send_saved(state: &EditorState) {
    editor_web_send(
        state,
        serde_json::json!({
            "type": "saved",
            "file": state.current.as_ref().map(|p| editor_display_slash(p)),
        }),
    );
}

/// Native-fallback confirmation (web mode prompts in-page instead).
pub(crate) fn editor_confirm_native(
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

pub(crate) fn editor_request_restart(state: &EditorState) {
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
pub(crate) fn editor_save_current(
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

pub(crate) fn editor_create_file(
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
pub(crate) fn editor_rename_file(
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
pub(crate) fn editor_delete_current(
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
pub(crate) fn editor_fallback_to_native(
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

pub(crate) fn editor_handle_web_message(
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
pub(crate) fn editor_drain_web_messages(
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

pub(crate) fn editor_load_file(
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


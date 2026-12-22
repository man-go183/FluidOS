//! WebView2 + Monaco code editor surface (default editor backend).
//!
//! Follows the webview2-com sample pattern: async environment and
//! controller creation through the `*_CompletedHandler::
//! wait_for_async_operation` helpers (which pump messages while
//! waiting), `WebMessageReceived` for Monaco -> host content sync,
//! `ExecuteScript` for host -> Monaco file loads.
//!
//! The host page lives in `assets/monaco/` (vendored Monaco) and is
//! mapped to the `https://fluidos.local/` virtual host. Any failure
//! here returns `Err`; the caller falls back to the native RichEdit
//! editor so the editor window still opens on machines without the
//! WebView2 runtime.

use std::path::Path;
use std::sync::{Arc, Mutex};

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::*;
use windows60::core::{Error as CoreError60, Interface as _, HRESULT};
use windows60::Win32::Foundation::{E_POINTER, HWND as HWND60, RECT as RECT60};

#[derive(Debug)]
pub enum WvError {
    Web(webview2_com::Error),
    Win(CoreError60),
}

impl std::fmt::Display for WvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WvError::Web(e) => write!(f, "{e}"),
            WvError::Win(e) => write!(f, "{e}"),
        }
    }
}
impl From<webview2_com::Error> for WvError {
    fn from(e: webview2_com::Error) -> Self {
        WvError::Web(e)
    }
}
impl From<CoreError60> for WvError {
    fn from(e: CoreError60) -> Self {
        WvError::Win(e)
    }
}
impl From<HRESULT> for WvError {
    fn from(e: HRESULT) -> Self {
        WvError::Win(CoreError60::from(e))
    }
}
type WvResult<T> = std::result::Result<T, WvError>;

/// Window message posted to the editor window when the page sends
/// a message (drained from `WebEditor::pending` in editor_proc).
pub const WM_EDITOR_WEB: u32 = 0x8123;

/// Live WebView2 editor. Raw COM pointers are stored as usize because
/// `EditorState` lives in the host's message-loop thread and is only
/// touched there; `shutdown` reconstructs and releases them.
pub struct WebEditor {
    pub controller_raw: usize,
    pub webview_raw: usize,
    /// Latest document text pushed by Monaco on every edit.
    pub content: Arc<Mutex<String>>,
    /// Every parsed page message, in arrival order, until the host
    /// window drains it (WM_EDITOR_WEB). Lets the page drive file
    /// operations instead of only syncing content.
    pub pending: Arc<Mutex<Vec<serde_json::Value>>>,
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Create the environment (once per call; WebView2 caches internally).
fn create_environment() -> WvResult<ICoreWebView2Environment> {
    let (tx, rx) = std::sync::mpsc::channel();
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(|handler| unsafe {
            CreateCoreWebView2Environment(&handler).map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |error_code, environment| {
            error_code?;
            tx.send(environment.ok_or_else(|| CoreError60::from(E_POINTER)))
                .expect("send over mpsc channel");
            Ok(())
        }),
    )?;
    rx.recv().map_err(|_| WvError::Web(webview2_com::Error::SendError))?
        .map_err(WvError::Win)
}

/// Create a controller + webview over `parent_hwnd` (raw HWND usize),
/// map the Monaco folder to the virtual host, wire content sync, and
/// navigate to the editor page.
pub fn try_create(
    parent_hwnd: usize,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    monaco_dir: &Path,
) -> std::result::Result<WebEditor, String> {
    create_inner(parent_hwnd, x, y, width, height, monaco_dir).map_err(|e| e.to_string())
}

fn create_inner(
    parent_hwnd: usize,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    monaco_dir: &Path,
) -> WvResult<WebEditor> {
    let parent = HWND60(parent_hwnd as *mut std::ffi::c_void);
    let environment = create_environment()?;

    let (tx, rx) = std::sync::mpsc::channel();
    CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe {
            environment
                .CreateCoreWebView2Controller(parent, &handler)
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |error_code, controller| {
            error_code?;
            tx.send(controller.ok_or_else(|| CoreError60::from(E_POINTER)))
                .expect("send over mpsc channel");
            Ok(())
        }),
    )?;
    let controller = rx
        .recv()
        .map_err(|_| WvError::Web(webview2_com::Error::SendError))?
        .map_err(WvError::Win)?;

    unsafe {
        controller.SetBounds(RECT60 {
            left: x,
            top: y,
            right: x + width.max(1),
            bottom: y + height.max(1),
        })?;
        controller.SetIsVisible(true)?;
    }
    let webview = unsafe { controller.CoreWebView2()? };

    // Map assets/monaco -> https://fluidos.local/
    let folder_wide = wide(&monaco_dir.to_string_lossy());
    let host_wide = wide("fluidos.local");
    let webview3: ICoreWebView2_3 = webview.cast()?;
    unsafe {
        webview3.SetVirtualHostNameToFolderMapping(
            windows60::core::PCWSTR(host_wide.as_ptr()),
            windows60::core::PCWSTR(folder_wide.as_ptr()),
            COREWEBVIEW2_HOST_RESOURCE_ACCESS_KIND_ALLOW,
        )?;
    }

    // Monaco -> host content sync: every edit posts the full document.
    let content = Arc::new(Mutex::new(String::new()));
    let content_clone = content.clone();
    let pending = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let pending_clone = pending.clone();
    let parent_raw = parent_hwnd;
    let mut token: i64 = 0;
    unsafe {
        webview.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |_sender, args| {
                if let Some(args) = args {
                    let mut message = windows60::core::PWSTR(std::ptr::null_mut());
                    if args.WebMessageAsJson(&mut message).is_ok() {
                        let message = CoTaskMemPWSTR::from(message);
                        // The page postMessages a JSON *string*, so
                        // WebMessageAsJson yields a quoted JSON string;
                        // unwrap one level before reading fields.
                        let parsed = serde_json::from_str::<serde_json::Value>(&message.to_string());
                        let value = match parsed {
                            Ok(serde_json::Value::String(inner)) => {
                                serde_json::from_str::<serde_json::Value>(&inner)
                                    .unwrap_or(serde_json::Value::Null)
                            }
                            Ok(v) => v,
                            Err(_) => serde_json::Value::Null,
                        };
                        {
                            if let Ok(mut slot) = pending_clone.lock() {
                                slot.push(value.clone());
                            }
                            let _ = windows60::Win32::UI::WindowsAndMessaging::PostMessageW(
                                Some(HWND60(parent_raw as *mut std::ffi::c_void)),
                                WM_EDITOR_WEB,
                                windows60::Win32::Foundation::WPARAM(0),
                                windows60::Win32::Foundation::LPARAM(0),
                            );
                            match value.get("type").and_then(|v| v.as_str()) {
                                Some("ready") => {
                                    tracing::info!(
                                        "editor: Monaco ready (page signalled __fluidosReady)"
                                    );
                                }
                                Some("pageerror") => {
                                    tracing::warn!(
                                        message = %value.get("message").and_then(|v| v.as_str()).unwrap_or(""),
                                        source = %value.get("source").and_then(|v| v.as_str()).unwrap_or(""),
                                        lineno = %value.get("lineno").and_then(|v| v.as_u64()).unwrap_or(0),
                                        "editor: page error"
                                    );
                                }
                                Some("probe") => {
                                    tracing::warn!(
                                        has_require = %value.get("hasRequire").and_then(|v| v.as_str()).unwrap_or(""),
                                        has_monaco = %value.get("hasMonaco").and_then(|v| v.as_str()).unwrap_or(""),
                                        "editor: page probe (inline script ran, Monaco not yet loaded)"
                                    );
                                }
                                _ => {
                                    if let Some(text) = value.get("text").and_then(|v| v.as_str()) {
                                        if let Ok(mut slot) = content_clone.lock() {
                                            *slot = text.to_string();
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    let _ = token; // handler lives as long as the webview

    // Navigation diagnostics: distinguishes page-load failure (virtual
    // host mapping / file missing) from in-page JS failure (pageerror
    // reports / missing ready signal).
    let mut nav_token: i64 = 0;
    unsafe {
        webview.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(move |_sender, args| {
                match args {
                    Some(args) => {
                        let mut success = windows60::core::BOOL(0);
                        unsafe {
                            let _ = args.IsSuccess(&mut success);
                        }
                        let mut status = COREWEBVIEW2_WEB_ERROR_STATUS(0);
                        unsafe {
                            let _ = args.WebErrorStatus(&mut status);
                        }
                        tracing::info!(
                            success = success.0 != 0,
                            web_error_status = status.0,
                            "editor: navigation completed"
                        );
                    }
                    None => {
                        tracing::info!("editor: navigation completed (no args)");
                    }
                }
                Ok(())
            })),
            &mut nav_token,
        )?;
    }
    let _ = nav_token;

    // Leak the COM smart pointers into raw storage (released in shutdown).
    let controller_raw = controller.as_raw() as usize;
    let webview_raw = webview.as_raw() as usize;
    std::mem::forget(controller);
    std::mem::forget(webview);

    // Navigate; the page registers window.fluidosSetContent on load.
    let editor = WebEditor {
        controller_raw,
        webview_raw,
        content,
        pending,
    };
    eval_js_raw(
        editor.webview_raw,
        "window.__fluidosReady = false; window.fluidosSetContent = function(t, l) { window.__fluidosPending = [t, l]; };",
    )?;
    let url = CoTaskMemPWSTR::from("https://fluidos.local/index.html");
    unsafe {
        let webview_ref = ICoreWebView2::from_raw(editor.webview_raw as *mut std::ffi::c_void);
        let navigated = webview_ref.Navigate(*url.as_ref().as_pcwstr());
        std::mem::forget(webview_ref);
        navigated?;
    }
    Ok(editor)
}

fn eval_js_raw(webview_raw: usize, js: &str) -> WvResult<()> {
    let webview = unsafe { ICoreWebView2::from_raw(webview_raw as *mut std::ffi::c_void) };
    let result = eval_on(&webview, js);
    std::mem::forget(webview);
    result
}

fn eval_on(webview: &ICoreWebView2, js: &str) -> WvResult<()> {
    let webview_clone = webview.clone();
    let owned = js.to_string();
    ExecuteScriptCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe {
            let script = CoTaskMemPWSTR::from(owned.as_str());
            webview_clone
                .ExecuteScript(*script.as_ref().as_pcwstr(), &handler)
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(|error_code, _result| error_code),
    )?;
    Ok(())
}

/// Run JavaScript in the editor page (best-effort; errors are text).
pub fn eval_js(webview_raw: usize, js: &str) -> std::result::Result<(), String> {
    eval_js_raw(webview_raw, js).map_err(|e| e.to_string())
}

/// Load file content into Monaco, switching syntax by `language`.
pub fn set_content(webview_raw: usize, text: &str, language: &str) -> std::result::Result<(), String> {
    let text_json = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
    let lang_json = serde_json::to_string(language).unwrap_or_else(|_| "\"plaintext\"".to_string());
    eval_js(
        webview_raw,
        &format!(
            "if (window.fluidosSetContent) {{ window.fluidosSetContent({text_json}, {lang_json}); }} else {{ window.__fluidosPending = [{text_json}, {lang_json}]; }}"
        ),
    )
}

/// Send a JSON message to the page handler (`window.fluidosOnMessage`).
/// The page buffers messages that arrive before its UI is ready.
pub fn send_message(webview_raw: usize, value: &serde_json::Value) -> std::result::Result<(), String> {
    eval_js(
        webview_raw,
        &format!("if (window.fluidosOnMessage) {{ window.fluidosOnMessage({value}); }}"),
    )
}

/// Resize the webview surface.
pub fn set_bounds(controller_raw: usize, x: i32, y: i32, width: i32, height: i32) {
    unsafe {
        let controller =
            ICoreWebView2Controller::from_raw(controller_raw as *mut std::ffi::c_void);
        let _ = controller.SetBounds(RECT60 {
            left: x,
            top: y,
            right: x + width.max(1),
            bottom: y + height.max(1),
        });
        std::mem::forget(controller);
    }
}

/// Close the controller and release both COM references.
pub fn shutdown(controller_raw: usize, webview_raw: usize) {
    unsafe {
        let webview = ICoreWebView2::from_raw(webview_raw as *mut std::ffi::c_void);
        drop(webview);
        let controller =
            ICoreWebView2Controller::from_raw(controller_raw as *mut std::ffi::c_void);
        let _ = controller.Close();
        drop(controller);
    }
}

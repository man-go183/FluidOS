//! Native Windows window management and rendering.
//!
//! Build 1 scope: multiple windows, titled/borderless styles, rectangle /
//! rounded / elliptical window regions, layered transparency, click-through,
//! always-on-top, and Direct2D rendering (fills, text, images).
//! All HWNDs are owned on the calling UI thread (Win32 requirement).

use engine_core::{CoreError, CoreResult};

/// `WM_USER + 2137` (3161): cross-thread app message. The editor thread
/// posts this to the launcher/supervisor window; `window_proc` forwards it
/// as `UiEventKind::AppMessage` with the code in the event's `key_code`.
/// A named const is required here — match arms take patterns, and
/// `0x0400 + 2137` is an expression, not a pattern.
pub const APP_MESSAGE: u32 = 0x0400 + 2137;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
    pub const BLACK: Self = Self::new(0, 0, 0, 255);
    pub const WHITE: Self = Self::new(255, 255, 255, 255);
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WindowShape {
    Rectangle,
    Rounded { radius: f32 },
    Ellipse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowStyle {
    Titled,
    Borderless,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowOptions {
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub style: WindowStyle,
    pub shape: WindowShape,
    /// 255 = opaque. Below 255 the window is layered + uniformly transparent.
    pub alpha: u8,
    pub always_on_top: bool,
    pub click_through: bool,
    pub visible: bool,
}

impl Default for WindowOptions {
    fn default() -> Self {
        Self {
            title: "FluidOS".to_string(),
            x: 100,
            y: 100,
            width: 800,
            height: 600,
            style: WindowStyle::Titled,
            shape: WindowShape::Rectangle,
            alpha: 255,
            always_on_top: false,
            click_through: false,
            visible: true,
        }
    }
}

impl WindowOptions {
    pub fn borderless(width: i32, height: i32) -> Self {
        Self {
            style: WindowStyle::Borderless,
            width,
            height,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum DrawCommand {
    Clear(Color),
    FillRectangle { x: f32, y: f32, width: f32, height: f32, color: Color },
    FillRoundedRectangle { x: f32, y: f32, width: f32, height: f32, radius: f32, color: Color },
    FillEllipse { cx: f32, cy: f32, radius_x: f32, radius_y: f32, color: Color },
    Text { content: String, x: f32, y: f32, width: f32, height: f32, size: f32, color: Color },
    Image { path: std::path::PathBuf, x: f32, y: f32, width: f32, height: f32, opacity: f32 },
}

pub fn create_window(options: &WindowOptions, commands: Vec<DrawCommand>) -> CoreResult<WindowId> {
    #[cfg(windows)]
    {
        platform::create_window(options, commands)
    }
    #[cfg(not(windows))]
    {
        let _ = (options, commands);
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

pub fn close_window(id: WindowId) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::close_window(id)
    }
    #[cfg(not(windows))]
    {
        let _ = id;
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

pub fn set_position(id: WindowId, x: i32, y: i32) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::set_position(id, x, y)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, x, y);
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

pub fn set_size(id: WindowId, width: i32, height: i32) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::set_size(id, width, height)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, width, height);
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

pub fn set_always_on_top(id: WindowId, on_top: bool) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::set_always_on_top(id, on_top)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, on_top);
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

pub fn set_click_through(id: WindowId, click_through: bool) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::set_click_through(id, click_through)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, click_through);
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

pub fn set_alpha(id: WindowId, alpha: u8) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::set_alpha(id, alpha)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, alpha);
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

/// Create one window from `options`/`commands`, then run the message loop
/// until every window is closed.
pub fn run_app(options: &WindowOptions, commands: Vec<DrawCommand>) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::run_app(options, commands)
    }
    #[cfg(not(windows))]
    {
        let _ = (options, commands);
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

/// Run the message loop without creating a window (windows must already
/// have been created via `create_window`). Returns when the last window
/// is closed / quit is posted. Build 3 supervisor entry point.
pub fn run_message_loop() -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::run_message_loop()
    }
    #[cfg(not(windows))]
    {
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

/// Outcome of running an external test file through the test runner.
#[derive(Debug, Clone)]
pub struct TestReport {
    pub log_path: std::path::PathBuf,
    pub lines: Vec<String>,
    pub passed: usize,
    pub failed: usize,
}

/// Run an external plain-text test file (see tests/build1-test.txt for
/// the command format). Every line executes against the native bridge
/// and is logged PASS/FAIL to a copyable test-log.txt next to the exe.
pub fn run_test_file(path: &std::path::Path) -> CoreResult<TestReport> {
    #[cfg(windows)]
    {
        platform::run_test_file(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

/// Queue a draw command on an existing window (replayed on every paint,
/// and the window repaints immediately). Build 2's JS bridge uses this.
pub fn queue_command(id: WindowId, command: DrawCommand) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::queue_command(id, command)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, command);
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

/// Snapshot of a window's current options/state (`None` if it doesn't exist).
#[derive(Debug, Clone, PartialEq)]
pub struct WindowStateInfo {
    pub id: WindowId,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub alpha: u8,
    pub click_through: bool,
    pub always_on_top: bool,
}

pub fn window_state(id: WindowId) -> Option<WindowStateInfo> {
    #[cfg(windows)]
    {
        platform::window_state(id)
    }
    #[cfg(not(windows))]
    {
        let _ = id;
        None
    }
}

/// Raw HWND (as usize) for a window, for cross-thread PostMessage use.
pub fn hwnd_of(id: WindowId) -> Option<usize> {
    #[cfg(windows)]
    {
        platform::hwnd_of(id)
    }
    #[cfg(not(windows))]
    {
        let _ = id;
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiEventKind {
    MouseMove,
    MouseDown,
    MouseUp,
    MouseDoubleClick,
    KeyDown,
    KeyUp,
    Char,
    /// Cross-thread app message (WM_USER+2137); `key_code` carries the code.
    /// Used by the supervisor to receive commands from the editor thread.
    AppMessage,
    /// Global hotkey (WM_HOTKEY); `key_code` carries the registered hotkey id.
    HotKey,
    /// Tray icon callback (registered callback message); `key_code` carries
    /// the mouse message (low word of lparam, e.g. WM_LBUTTONUP), `x`
    /// carries the tray icon id (wparam).
    TrayCallback,
}

/// Input event dispatched to the registered handler on the UI thread.
#[derive(Debug, Clone, PartialEq)]
pub struct UiEvent {
    pub window_id: WindowId,
    pub kind: UiEventKind,
    /// Client coordinates for mouse events, else 0.
    pub x: i32,
    pub y: i32,
    /// 0 none, 1 left, 2 right, 3 middle (mouse events).
    pub button: u8,
    /// Win32 virtual-key code (key events), else 0.
    pub key_code: u32,
    /// Typed character (Char events), else '\0'.
    pub ch: char,
}

pub type UiEventHandler = Box<dyn FnMut(UiEvent) + Send>;
pub type TickHandler = Box<dyn FnMut() + Send>;
pub type DropScriptHandler = Box<dyn FnMut(std::path::PathBuf) + Send>;
/// Close-veto handler: return true from WM_CLOSE to keep the window alive
/// (the handler is responsible for hiding it if anything). Windows without
/// a veto (or when no handler is registered) close normally.
pub type CloseVetoHandler = Box<dyn FnMut(WindowId) -> bool + Send>;

/// Register (or clear, with `None`) the UI-event handler. Invoked on the
/// UI thread from the window procedure — safe to call JS bindings there.
pub fn set_event_handler(handler: Option<UiEventHandler>) {
    #[cfg(windows)]
    platform::set_event_handler(handler);
    #[cfg(not(windows))]
    let _ = handler;
}

/// Register (or clear) a ~50ms tick callback, driven by a thread timer in
/// the message loop. Used by the JS bridge to service timers.
pub fn set_tick_handler(handler: Option<TickHandler>) {
    #[cfg(windows)]
    platform::set_tick_handler(handler);
    #[cfg(not(windows))]
    let _ = handler;
}

/// Register (or clear) the handler for dropped `.js` files / experience
/// folders. `.txt` drops keep going to the legacy test runner.
pub fn set_drop_script_handler(handler: Option<DropScriptHandler>) {
    #[cfg(windows)]
    platform::set_drop_script_handler(handler);
    #[cfg(not(windows))]
    let _ = handler;
}

/// Register (or clear) the WM_CLOSE veto handler. Returning true keeps the
/// window (supervisor launcher hides itself instead of exiting).
pub fn set_close_veto_handler(handler: Option<CloseVetoHandler>) {
    #[cfg(windows)]
    platform::set_close_veto_handler(handler);
    #[cfg(not(windows))]
    let _ = handler;
}

/// Show or hide a window without destroying it.
pub fn set_visible(id: WindowId, visible: bool) -> CoreResult<()> {
    #[cfg(windows)]
    return platform::set_visible(id, visible);
    #[cfg(not(windows))]
    {
        let _ = (id, visible);
        Ok(())
    }
}

/// Register a global hotkey (id 1) for a window: `modifiers` is a
/// HOT_KEY_MODIFIERS bitmask (MOD_CONTROL=2, MOD_ALT=1, MOD_SHIFT=4,
/// MOD_WIN=8), `vk` a virtual-key code. Fires as UiEventKind::HotKey.
pub fn register_hotkey(id: WindowId, modifiers: u32, vk: u32) -> CoreResult<()> {
    #[cfg(windows)]
    return platform::register_hotkey(id, modifiers, vk);
    #[cfg(not(windows))]
    {
        let _ = (id, modifiers, vk);
        Ok(())
    }
}

/// Unregister the global hotkey (id 1) previously registered for a window.
pub fn unregister_hotkey(id: WindowId) -> CoreResult<()> {
    #[cfg(windows)]
    return platform::unregister_hotkey(id);
    #[cfg(not(windows))]
    {
        let _ = id;
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use super::{
        Color, CoreError, CoreResult, DrawCommand, DropScriptHandler, TestReport, TickHandler,
        UiEvent, UiEventHandler, UiEventKind, WindowId, WindowOptions, WindowShape, WindowStateInfo,
        WindowStyle,
    };
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use windows::core::{w, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, LPARAM, LRESULT, WPARAM, HWND};
    use windows::Win32::Graphics::Direct2D::{
        D2D1CreateFactory, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_DRAW_TEXT_OPTIONS_NONE,
        D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_HWND_RENDER_TARGET_PROPERTIES,
        D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_ROUNDED_RECT, ID2D1Bitmap,
        ID2D1Factory, ID2D1HwndRenderTarget,
    };
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D1_COLOR_F, D2D_POINT_2F, D2D_RECT_F, D2D_SIZE_U,
    };
    use windows::Win32::Graphics::DirectWrite::{
        DWriteCreateFactory, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL,
        DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_NORMAL, IDWriteFactory,
    };
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateEllipticRgn, CreateRoundRectRgn, EndPaint, InvalidateRect, PAINTSTRUCT,
        SetWindowRgn, UpdateWindow,
    };
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
        WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HOT_KEY_MODIFIERS,
        GetWindowLongPtrW, PostQuitMessage, RegisterClassW, SetLayeredWindowAttributes, SetTimer,
        SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, CS_DBLCLKS, CS_HREDRAW,
        CS_VREDRAW,
        GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOPMOST, LWA_ALPHA, MSG, SW_SHOW, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WINDOW_EX_STYLE, WM_CHAR, WM_DESTROY,
        RegisterHotKey, UnregisterHotKey, WM_CLOSE, WM_DROPFILES, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP,
        WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP,
        SW_HIDE, WM_SIZE, WM_TIMER, WNDCLASSW, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
    };

    mod test_runner;
    pub use test_runner::run_test_file;

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    struct NativeWindow {
        #[allow(dead_code)]
        id: WindowId,
        hwnd: HWND,
        options: WindowOptions,
        commands: Vec<DrawCommand>,
        width: u32,
        height: u32,
        target: Option<ID2D1HwndRenderTarget>,
        dwrite: Option<IDWriteFactory>,
        images: HashMap<PathBuf, ID2D1Bitmap>,
    }

    thread_local! {
        static WINDOWS: RefCell<HashMap<WindowId, NativeWindow>> = RefCell::new(HashMap::new());
        static CLASS_REGISTERED: RefCell<bool> = const { RefCell::new(false) };
        static EVENT_HANDLER: RefCell<Option<UiEventHandler>> = const { RefCell::new(None) };
        static TICK_HANDLER: RefCell<Option<TickHandler>> = const { RefCell::new(None) };
        static DROP_SCRIPT_HANDLER: RefCell<Option<DropScriptHandler>> = const { RefCell::new(None) };
        static CLOSE_VETO_HANDLER: RefCell<Option<super::CloseVetoHandler>> = const { RefCell::new(None) };
    }

    fn err(message: String) -> CoreError {
        CoreError::Message(message)
    }

    fn to_wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn color_to_d2d(color: Color) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: color.r as f32 / 255.0,
            g: color.g as f32 / 255.0,
            b: color.b as f32 / 255.0,
            a: color.a as f32 / 255.0,
        }
    }

    fn ensure_class() -> CoreResult<()> {
        let already = CLASS_REGISTERED.with(|cell| *cell.borrow());
        if already {
            return Ok(());
        }
        unsafe {
            let hinstance: HINSTANCE = GetModuleHandleW(None)
                .map_err(|e| err(format!("GetModuleHandleW failed: {e}")))?.into();
            let class_name = w!("FluidOSWindow");
            let window_class = WNDCLASSW {
                // CS_DBLCLKS is required for WM_LBUTTONDBLCLK to be sent at all.
                style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
                lpfnWndProc: Some(window_proc),
                hInstance: hinstance,
                lpszClassName: class_name,
                ..Default::default()
            };
            let atom = RegisterClassW(&window_class);
            if atom == 0 {
                let code = windows::Win32::Foundation::GetLastError();
                // 1410 = ERROR_CLASS_ALREADY_EXISTS (e.g. second loop in one process)
                if code.0 != 1410 {
                    return Err(err(format!("RegisterClassW failed, GetLastError={}", code.0)));
                }
            }
            CLASS_REGISTERED.with(|cell| *cell.borrow_mut() = true);
            Ok(())
        }
    }

    fn apply_shape(hwnd: HWND, options: &WindowOptions, width: u32, height: u32) {
        unsafe {
            match options.shape {
                WindowShape::Rectangle => {
                    SetWindowRgn(hwnd, None, true);
                }
                WindowShape::Rounded { radius } => {
                    let diameter = ((radius * 2.0).ceil() as i32).max(1);
                    let region = CreateRoundRectRgn(
                        0,
                        0,
                        width as i32 + 1,
                        height as i32 + 1,
                        diameter,
                        diameter,
                    );
                    SetWindowRgn(hwnd, region, true);
                }
                WindowShape::Ellipse => {
                    let region = CreateEllipticRgn(0, 0, width as i32 + 1, height as i32 + 1);
                    SetWindowRgn(hwnd, region, true);
                }
            }
        }
    }

    fn apply_alpha(hwnd: HWND, alpha: u8) -> CoreResult<()> {
        unsafe {
            SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA)
                .map_err(|e| err(format!("SetLayeredWindowAttributes failed (alpha={alpha}): {e}")))?;
            Ok(())
        }
    }

    fn get_hwnd(id: WindowId) -> CoreResult<HWND> {
        WINDOWS.with(|cell| {
            let map = cell.borrow();
            map.get(&id)
                .map(|state| state.hwnd)
                .ok_or_else(|| err(format!("window not found: {:?}", id)))
        })
    }

    pub fn queue_command(id: WindowId, command: DrawCommand) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        WINDOWS.with(|cell| {
            if let Some(state) = cell.borrow_mut().get_mut(&id) {
                state.commands.push(command);
            }
        });
        unsafe {
            let _ = InvalidateRect(hwnd, None, true);
        }
        Ok(())
    }

    pub fn window_state(id: WindowId) -> Option<WindowStateInfo> {
        WINDOWS.with(|cell| {
            cell.borrow().get(&id).map(|state| WindowStateInfo {
                id,
                x: state.options.x,
                y: state.options.y,
                width: state.options.width,
                height: state.options.height,
                alpha: state.options.alpha,
                click_through: state.options.click_through,
                always_on_top: state.options.always_on_top,
            })
        })
    }

    pub fn hwnd_of(id: WindowId) -> Option<usize> {
        get_hwnd(id).ok().map(|hwnd| hwnd.0 as usize)
    }

    pub fn set_event_handler(handler: Option<UiEventHandler>) {
        EVENT_HANDLER.with(|cell| *cell.borrow_mut() = handler);
    }

    pub fn set_tick_handler(handler: Option<TickHandler>) {
        let active = handler.is_some();
        TICK_HANDLER.with(|cell| *cell.borrow_mut() = handler);
        if active {
            // Thread timer (NULL hwnd): messages arrive with hwnd invalid in
            // run_message_loop and are routed to the tick handler.
            unsafe {
                SetTimer(None, 1, 50, None);
            }
        }
    }

    pub fn set_drop_script_handler(handler: Option<DropScriptHandler>) {
        DROP_SCRIPT_HANDLER.with(|cell| *cell.borrow_mut() = handler);
    }

    fn dispatch_ui_event(
        hwnd: HWND,
        kind: UiEventKind,
        x: i32,
        y: i32,
        button: u8,
        key_code: u32,
        ch: char,
    ) {
        let id = WINDOWS.with(|cell| {
            cell.borrow()
                .iter()
                .find(|(_, state)| state.hwnd == hwnd)
                .map(|(id, _)| *id)
        });
        let Some(id) = id else { return };
        EVENT_HANDLER.with(|cell| {
            if let Some(handler) = cell.borrow_mut().as_mut() {
                handler(UiEvent { window_id: id, kind, x, y, button, key_code, ch });
            }
        });
    }

    fn invoke_tick() {
        TICK_HANDLER.with(|cell| {
            if let Some(handler) = cell.borrow_mut().as_mut() {
                handler();
            }
        });
    }

    pub fn create_window(options: &WindowOptions, commands: Vec<DrawCommand>) -> CoreResult<WindowId> {
        ensure_class()?;
        unsafe {
            let hinstance: HINSTANCE = GetModuleHandleW(None)
                .map_err(|e| err(format!("GetModuleHandleW failed: {e}")))?.into();

            let mut ex_style = WINDOW_EX_STYLE(0);
            if options.style == WindowStyle::Borderless {
                ex_style |= WS_EX_APPWINDOW;
            }
            if options.always_on_top {
                ex_style |= WS_EX_TOPMOST;
            }
            let needs_layered = options.alpha < 255 || options.click_through;
            if needs_layered {
                ex_style |= WS_EX_LAYERED;
            }
            if options.click_through {
                ex_style |= WS_EX_TRANSPARENT;
            }

            let mut style = match options.style {
                WindowStyle::Titled => WS_OVERLAPPEDWINDOW,
                WindowStyle::Borderless => WS_POPUP,
            };
            if options.visible {
                style |= WS_VISIBLE;
            }

            let class_name = w!("FluidOSWindow");
            let title_wide = to_wide(&options.title);
            let hwnd = CreateWindowExW(
                ex_style,
                class_name,
                PCWSTR(title_wide.as_ptr()),
                style,
                options.x,
                options.y,
                options.width.max(1),
                options.height.max(1),
                None,
                None,
                hinstance,
                None,
            )
            .map_err(|e| err(format!("CreateWindowExW failed: {e}")))?;

            let id = WindowId(NEXT_ID.fetch_add(1, Ordering::SeqCst));
            let state = NativeWindow {
                id,
                hwnd,
                options: options.clone(),
                commands,
                width: options.width.max(1) as u32,
                height: options.height.max(1) as u32,
                target: None,
                dwrite: None,
                images: HashMap::new(),
            };
            WINDOWS.with(|cell| {
                cell.borrow_mut().insert(id, state);
            });

            DragAcceptFiles(hwnd, true);
            apply_shape(hwnd, options, state_width(id), state_height(id));
            if needs_layered {
                apply_alpha(hwnd, options.alpha)?;
            }
            if options.visible {
                ShowWindow(hwnd, SW_SHOW);
                // No UpdateWindow here: a synchronous paint now would present
                // an empty frame before the caller queues any draw commands.
                // The first natural paint (queued by WS_VISIBLE) already
                // invalidates the client area.
            }
            // Create the D2D render target eagerly, outside any WM_PAINT and
            // after the window is shown. Targets first created inside paint
            // presented blank frames in Build 1 testing (main/circle stayed
            // white/grey while the one window preloaded outside paint —
            // after ShowWindow — rendered correctly).
            WINDOWS.with(|cell| {
                if let Some(state) = cell.borrow_mut().get_mut(&id) {
                    if let Err(e) = ensure_target(state) {
                        tracing::error!(window_id = id.0, error = %e, "initial render target creation failed");
                    }
                }
            });
            tracing::info!(window_id = id.0, title = %options.title, "window created PASS");
            Ok(id)
        }
    }

    fn state_width(id: WindowId) -> u32 {
        WINDOWS.with(|cell| cell.borrow().get(&id).map(|s| s.width).unwrap_or(0))
    }

    fn state_height(id: WindowId) -> u32 {
        WINDOWS.with(|cell| cell.borrow().get(&id).map(|s| s.height).unwrap_or(0))
    }

    pub fn close_window(id: WindowId) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        unsafe {
            DestroyWindow(hwnd);
        }
        tracing::info!(window_id = id.0, "window closed PASS");
        Ok(())
    }

    pub fn set_close_veto_handler(handler: Option<super::CloseVetoHandler>) {
        CLOSE_VETO_HANDLER.with(|cell| *cell.borrow_mut() = handler);
    }

    pub fn set_visible(id: WindowId, visible: bool) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        unsafe {
            let _ = ShowWindow(hwnd, if visible { SW_SHOW } else { SW_HIDE });
        }
        WINDOWS.with(|cell| {
            if let Some(state) = cell.borrow_mut().get_mut(&id) {
                state.options.visible = visible;
            }
        });
        Ok(())
    }

    pub fn register_hotkey(id: WindowId, modifiers: u32, vk: u32) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        unsafe {
            RegisterHotKey(hwnd, 1, HOT_KEY_MODIFIERS(modifiers), vk)
                .map_err(|e| err(format!("RegisterHotKey failed: {e}")))?;
        }
        Ok(())
    }

    pub fn unregister_hotkey(id: WindowId) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        unsafe {
            UnregisterHotKey(hwnd, 1).map_err(|e| err(format!("UnregisterHotKey failed: {e}")))?;
        }
        Ok(())
    }

    pub fn set_position(id: WindowId, x: i32, y: i32) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        unsafe {
            SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE)
                .map_err(|e| err(format!("SetWindowPos(move) failed: {e}")))?;
        }
        WINDOWS.with(|cell| {
            if let Some(state) = cell.borrow_mut().get_mut(&id) {
                state.options.x = x;
                state.options.y = y;
            }
        });
        Ok(())
    }

    pub fn set_size(id: WindowId, width: i32, height: i32) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        let (x, y) = WINDOWS.with(|cell| {
            cell.borrow()
                .get(&id)
                .map(|s| (s.options.x, s.options.y))
                .unwrap_or((0, 0))
        });
        unsafe {
            SetWindowPos(hwnd, None, x, y, width, height, SWP_NOZORDER | SWP_NOACTIVATE)
                .map_err(|e| err(format!("SetWindowPos(size) failed: {e}")))?;
        }
        WINDOWS.with(|cell| {
            if let Some(state) = cell.borrow_mut().get_mut(&id) {
                state.options.width = width;
                state.options.height = height;
                state.width = width.max(1) as u32;
                state.height = height.max(1) as u32;
            }
        });
        Ok(())
    }

    pub fn set_always_on_top(id: WindowId, on_top: bool) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        unsafe {
            let insert_after = if on_top { HWND_TOPMOST } else { HWND_NOTOPMOST };
            SetWindowPos(hwnd, insert_after, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE)
                .map_err(|e| err(format!("SetWindowPos(always-on-top) failed: {e}")))?;
        }
        WINDOWS.with(|cell| {
            if let Some(state) = cell.borrow_mut().get_mut(&id) {
                state.options.always_on_top = on_top;
            }
        });
        Ok(())
    }

    pub fn set_click_through(id: WindowId, click_through: bool) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        unsafe {
            let mut ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            if click_through {
                ex |= WS_EX_TRANSPARENT.0 as isize;
                ex |= WS_EX_LAYERED.0 as isize;
            } else {
                ex &= !(WS_EX_TRANSPARENT.0 as isize);
            }
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
            SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED)
                .map_err(|e| err(format!("SetWindowPos(click-through) failed: {e}")))?;
            let _ = InvalidateRect(hwnd, None, true);
        }
        WINDOWS.with(|cell| {
            if let Some(state) = cell.borrow_mut().get_mut(&id) {
                state.options.click_through = click_through;
            }
        });
        Ok(())
    }

    pub fn set_alpha(id: WindowId, alpha: u8) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        unsafe {
            let mut ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            ex |= WS_EX_LAYERED.0 as isize;
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
            apply_alpha(hwnd, alpha)?;
        }
        WINDOWS.with(|cell| {
            if let Some(state) = cell.borrow_mut().get_mut(&id) {
                state.options.alpha = alpha;
            }
        });
        Ok(())
    }

    pub fn run_message_loop() -> CoreResult<()> {
        unsafe {
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {
                // Thread timer (NULL hwnd) set by set_tick_handler: route to
                // the tick callback instead of DispatchMessage (it has no
                // target window procedure).
                if message.message == WM_TIMER && message.hwnd.is_invalid() {
                    invoke_tick();
                    continue;
                }
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        Ok(())
    }

    pub fn run_app(options: &WindowOptions, commands: Vec<DrawCommand>) -> CoreResult<()> {
        let _id = create_window(options, commands)?;
        run_message_loop()
    }

    fn run_and_log(path: &std::path::Path) {
        match run_test_file(path) {
            Ok(report) => tracing::info!(
                passed = report.passed,
                failed = report.failed,
                log = %report.log_path.display(),
                "test run finished (copyable log written)"
            ),
            Err(e) => tracing::error!(error = %e, "test run failed to start"),
        }
    }

    fn open_test_file_picker(hwnd: HWND) {
        unsafe {
            let filter: Vec<u16> = "Text files (*.txt)\0*.txt\0All files (*.*)\0*.*\0\0"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut filename = vec![0u16; 1024];
            let mut ofn = OPENFILENAMEW {
                lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
                hwndOwner: hwnd,
                lpstrFilter: PCWSTR(filter.as_ptr()),
                lpstrFile: PWSTR(filename.as_mut_ptr()),
                nMaxFile: filename.len() as u32,
                lpstrTitle: w!("Select test file"),
                Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
                ..Default::default()
            };
            if GetOpenFileNameW(&mut ofn).as_bool() {
                let end = filename
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(filename.len());
                let chosen = String::from_utf16_lossy(&filename[..end]);
                tracing::info!(file = %chosen, "test file picked, running test runner");
                run_and_log(std::path::Path::new(&chosen));
            }
        }
    }

    fn handle_drop(wparam: WPARAM) {
        unsafe {
            let hdrop = HDROP(wparam.0 as *mut std::ffi::c_void);
            let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
            if count > 1 {
                tracing::warn!(count, "multiple files dropped; running only the first");
            }
            let len = DragQueryFileW(hdrop, 0, None);
            if len == 0 {
                DragFinish(hdrop);
                return;
            }
            let mut buffer = vec![0u16; (len + 1) as usize];
            let copied = DragQueryFileW(hdrop, 0, Some(&mut buffer));
            DragFinish(hdrop);
            if copied == 0 {
                tracing::warn!("dropped file path was empty");
                return;
            }
            let path_string = String::from_utf16_lossy(&buffer[..copied as usize]);
            let dropped = std::path::PathBuf::from(&path_string);
            let is_js = dropped
                .extension()
                .map(|ext| ext == "js" || ext == "mjs")
                .unwrap_or(false);
            if dropped.is_dir() || is_js {
                // Build 2 input port: JS file / experience folder.
                let handled = DROP_SCRIPT_HANDLER.with(|cell| {
                    let mut slot = cell.borrow_mut();
                    match slot.as_mut() {
                        Some(handler) => {
                            handler(dropped.clone());
                            true
                        }
                        None => false,
                    }
                });
                if !handled {
                    tracing::warn!(file = %path_string, "JS/experience dropped but no script handler registered (host must call set_drop_script_handler)");
                }
                return;
            }
            tracing::info!(file = %path_string, "test file dropped, running test runner");
            run_and_log(std::path::Path::new(&path_string));
        }
    }

    fn on_size(hwnd: HWND, lparam: LPARAM) {
        let width = (lparam.0 & 0xffff) as u32;
        let height = ((lparam.0 >> 16) & 0xffff) as u32;
        if width == 0 || height == 0 {
            return;
        }
        let (options, target) = WINDOWS.with(|cell| {
            let mut map = cell.borrow_mut();
            if let Some(state) = map.values_mut().find(|s| s.hwnd == hwnd) {
                state.width = width;
                state.height = height;
                state.options.width = width as i32;
                state.options.height = height as i32;
                (Some(state.options.clone()), state.target.clone())
            } else {
                (None, None)
            }
        });
        if let (Some(options), Some(target)) = (options, target) {
            apply_shape(hwnd, &options, width, height);
            let _ = unsafe { target.Resize(&D2D_SIZE_U { width, height }) };
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_PAINT => {
                paint(hwnd);
                LRESULT(0)
            }
            WM_SIZE => {
                on_size(hwnd, lparam);
                LRESULT(0)
            }
            WM_DROPFILES => {
                handle_drop(wparam);
                LRESULT(0)
            }
            WM_KEYDOWN => {
                dispatch_ui_event(hwnd, UiEventKind::KeyDown, 0, 0, 0, wparam.0 as u32, '\0');
                // No hardcoded Esc-close (Build 3): Esc is a normal key event;
                // the experience/supervisor code decides what it means.
                if wparam.0 == 0x71 && (lparam.0 & (1 << 30)) == 0 {
                    // VK_F2 (non-repeat): backup file picker if drag-drop fails
                    open_test_file_picker(hwnd);
                }
                LRESULT(0)
            }
            WM_KEYUP => {
                dispatch_ui_event(hwnd, UiEventKind::KeyUp, 0, 0, 0, wparam.0 as u32, '\0');
                LRESULT(0)
            }
            WM_CHAR => {
                let ch = char::from_u32(wparam.0 as u32).unwrap_or('\0');
                dispatch_ui_event(hwnd, UiEventKind::Char, 0, 0, 0, 0, ch);
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                dispatch_ui_event(hwnd, UiEventKind::MouseMove, x, y, 0, 0, '\0');
                LRESULT(0)
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let button = if msg == WM_LBUTTONDOWN { 1 } else if msg == WM_RBUTTONDOWN { 2 } else { 3 };
                dispatch_ui_event(hwnd, UiEventKind::MouseDown, x, y, button, 0, '\0');
                LRESULT(0)
            }
            WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let button = if msg == WM_LBUTTONUP { 1 } else if msg == WM_RBUTTONUP { 2 } else { 3 };
                dispatch_ui_event(hwnd, UiEventKind::MouseUp, x, y, button, 0, '\0');
                LRESULT(0)
            }
            WM_LBUTTONDBLCLK => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                dispatch_ui_event(hwnd, UiEventKind::MouseDoubleClick, x, y, 1, 0, '\0');
                LRESULT(0)
            }
            crate::APP_MESSAGE => {
                // WM_USER+2137: cross-thread app message (e.g. editor -> supervisor).
                dispatch_ui_event(hwnd, UiEventKind::AppMessage, 0, 0, 0, wparam.0 as u32, '\0');
                LRESULT(0)
            }
            WM_CLOSE => {
                // Vetoable close: the registered handler decides (supervisor
                // launcher hides itself so experiences keep running). No
                // handler (or false) falls through to the default destroy.
                let window_id = WINDOWS.with(|cell| {
                    cell.borrow()
                        .iter()
                        .find(|(_, state)| state.hwnd == hwnd)
                        .map(|(id, _)| *id)
                });
                let vetoed = window_id
                    .and_then(|id| {
                        CLOSE_VETO_HANDLER.with(|cell| cell.borrow_mut().as_mut().map(|h| h(id)))
                    })
                    .unwrap_or(false);
                if vetoed {
                    LRESULT(0)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            WM_HOTKEY => {
                dispatch_ui_event(hwnd, UiEventKind::HotKey, 0, 0, 0, wparam.0 as u32, '\0');
                LRESULT(0)
            }
            // Tray icon callback message (0x8001 = WM_APP+1, registered by
            // the supervisor via NOTIFYICONDATAW.uCallbackMessage).
            0x8001 => {
                dispatch_ui_event(
                    hwnd,
                    UiEventKind::TrayCallback,
                    wparam.0 as i32,
                    0,
                    0,
                    (lparam.0 & 0xFFFF) as u32,
                    '\0',
                );
                LRESULT(0)
            }
            WM_DESTROY => {
                let (remaining, remaining_visible) = WINDOWS.with(|cell| {
                    let mut map = cell.borrow_mut();
                    map.retain(|_, state| state.hwnd != hwnd);
                    let visible = map.values().filter(|s| s.options.visible).count();
                    (map.len(), visible)
                });
                tracing::info!(hwnd = hwnd.0 as isize, remaining, remaining_visible, "window destroyed");
                // Quit when no VISIBLE windows remain. Invisible windows (the
                // runtime mode's hidden keep-alive) must not block exit:
                // closing the experience's last visible window ends the
                // process, while a windowless background script (no destroy
                // event at all) still stays alive on its timers.
                if remaining_visible == 0 {
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn paint(hwnd: HWND) {
        unsafe {
            let mut paint_struct = PAINTSTRUCT::default();
            let _dc = BeginPaint(hwnd, &mut paint_struct);
            if let Err(e) = render(hwnd) {
                tracing::error!(error = %e, "render failed");
            }
            EndPaint(hwnd, &paint_struct);
        }
    }

    fn ensure_target(state: &mut NativeWindow) -> CoreResult<ID2D1HwndRenderTarget> {
        if let Some(target) = &state.target {
            return Ok(target.clone());
        }
        unsafe {
            let factory: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                    .map_err(|e| err(format!("D2D1CreateFactory failed: {e}")))?;
            let target_props = D2D1_RENDER_TARGET_PROPERTIES {
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd: state.hwnd,
                // Explicit pixel size: leaving this (0,0) produced 0x0 targets
                // that presented blank frames (creation-time WM_SIZE arrives
                // before the window state is registered, so on_size never
                // resized them). Only the test's `resize` command accidentally
                // fixed one window's target via Resize — diagnosed from logs.
                pixelSize: D2D_SIZE_U { width: state.width, height: state.height },
                presentOptions: D2D1_PRESENT_OPTIONS_NONE,
                ..Default::default()
            };
            let target = factory
                .CreateHwndRenderTarget(&target_props, &hwnd_props)
                .map_err(|e| err(format!("CreateHwndRenderTarget failed: {e}")))?;
            let _ = target.Resize(&D2D_SIZE_U { width: state.width, height: state.height });
            let size = target.GetSize();
            tracing::debug!(hwnd = state.hwnd.0 as isize, width = size.width, height = size.height, "render target created");
            state.target = Some(target.clone());
            Ok(target)
        }
    }

    /// Force a synchronous repaint of every window (invalidate + UpdateWindow)
    /// so the presented frame deterministically reflects all queued commands,
    /// instead of depending on when the message loop next dispatches WM_PAINT.
    fn repaint_all() {
        let hwnds: Vec<HWND> = WINDOWS.with(|cell| {
            cell.borrow().values().map(|state| state.hwnd).collect()
        });
        unsafe {
            for hwnd in hwnds {
                let _ = InvalidateRect(hwnd, None, false);
                let _ = UpdateWindow(hwnd);
            }
        }
    }

    /// Synchronously decode + create the D2D bitmap for `path` on window `id`
    /// and cache it, so failures surface immediately (test runner) instead of
    /// being swallowed as a paint-time warning. Render reuses the cache.
    fn preload_image(id: WindowId, path: &PathBuf) -> CoreResult<()> {
        WINDOWS.with(|cell| {
            let mut map = cell.borrow_mut();
            let state = map
                .get_mut(&id)
                .ok_or_else(|| err(format!("preload_image: window {id:?} not found")))?;
            if state.images.contains_key(path) {
                return Ok(());
            }
            let target = ensure_target(state)?;
            let bitmap = load_bitmap(&target, path)?;
            state.images.insert(path.clone(), bitmap);
            Ok(())
        })
    }

    fn ensure_dwrite(state: &mut NativeWindow) -> CoreResult<IDWriteFactory> {
        if let Some(factory) = &state.dwrite {
            return Ok(factory.clone());
        }
        unsafe {
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .map_err(|e| err(format!("DWriteCreateFactory failed: {e}")))?;
            state.dwrite = Some(factory.clone());
            Ok(factory)
        }
    }

    fn load_bitmap(
        target: &ID2D1HwndRenderTarget,
        path: &PathBuf,
    ) -> CoreResult<ID2D1Bitmap> {
        unsafe {
            let wide = to_wide(&path.to_string_lossy());
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| err(format!("WIC factory failed: {e}")))?;
            let decoder = factory
                .CreateDecoderFromFilename(
                    PCWSTR(wide.as_ptr()),
                    None,
                    windows::Win32::Foundation::GENERIC_ACCESS_RIGHTS(0x8000_0000),
                    WICDecodeMetadataCacheOnDemand,
                )
                .map_err(|e| err(format!("WIC decoder failed for {}: {e}", path.display())))?;
            let frame = decoder
                .GetFrame(0)
                .map_err(|e| err(format!("WIC GetFrame failed: {e}")))?;
            let converter = factory
                .CreateFormatConverter()
                .map_err(|e| err(format!("WIC CreateFormatConverter failed: {e}")))?;
            converter
                .Initialize(&frame, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)
                .map_err(|e| err(format!("WIC converter Initialize failed: {e}")))?;
            let bitmap = target
                .CreateBitmapFromWicBitmap(&converter, None)
                .map_err(|e| err(format!("CreateBitmapFromWicBitmap failed: {e}")))?;
            Ok(bitmap)
        }
    }

    fn render(hwnd: HWND) -> CoreResult<()> {
        WINDOWS.with(|cell| {
            let mut map = cell.borrow_mut();
            let state = map
                .values_mut()
                .find(|s| s.hwnd == hwnd)
                .ok_or_else(|| err("paint: window state not found".to_string()))?;

            let target = ensure_target(state)?;
            let commands = state.commands.clone();
            let target_size = unsafe { target.GetSize() };
            tracing::debug!(hwnd = hwnd.0 as isize, commands = commands.len(), target_width = target_size.width, target_height = target_size.height, "paint");

            unsafe {
                target.BeginDraw();
                for command in &commands {
                    match command {
                        DrawCommand::Clear(color) => {
                            target.Clear(Some(&color_to_d2d(*color)));
                        }
                        DrawCommand::FillRectangle { x, y, width, height, color } => {
                            match target.CreateSolidColorBrush(&color_to_d2d(*color), None) {
                                Ok(brush) => target.FillRectangle(
                                    &D2D_RECT_F {
                                        left: *x,
                                        top: *y,
                                        right: x + width,
                                        bottom: y + height,
                                    },
                                    &brush,
                                ),
                                Err(e) => tracing::error!(error = %e, "brush create failed"),
                            }
                        }
                        DrawCommand::FillRoundedRectangle { x, y, width, height, radius, color } => {
                            match target.CreateSolidColorBrush(&color_to_d2d(*color), None) {
                                Ok(brush) => target.FillRoundedRectangle(
                                    &D2D1_ROUNDED_RECT {
                                        rect: D2D_RECT_F {
                                            left: *x,
                                            top: *y,
                                            right: x + width,
                                            bottom: y + height,
                                        },
                                        radiusX: *radius,
                                        radiusY: *radius,
                                    },
                                    &brush,
                                ),
                                Err(e) => tracing::error!(error = %e, "brush create failed"),
                            }
                        }
                        DrawCommand::FillEllipse { cx, cy, radius_x, radius_y, color } => {
                            match target.CreateSolidColorBrush(&color_to_d2d(*color), None) {
                                Ok(brush) => target.FillEllipse(
                                    &D2D1_ELLIPSE {
                                        point: D2D_POINT_2F { x: *cx, y: *cy },
                                        radiusX: *radius_x,
                                        radiusY: *radius_y,
                                    },
                                    &brush,
                                ),
                                Err(e) => tracing::error!(error = %e, "brush create failed"),
                            }
                        }
                        DrawCommand::Text { content, x, y, width, height, size, color } => {
                            match draw_text(state, &target, content, *x, *y, *width, *height, *size, *color) {
                                Ok(()) => {}
                                Err(e) => tracing::error!(error = %e, "draw text failed"),
                            }
                        }
                        DrawCommand::Image { path, x, y, width, height, opacity } => {
                            if !state.images.contains_key(path) {
                                match load_bitmap(&target, path) {
                                    Ok(bitmap) => {
                                        state.images.insert(path.clone(), bitmap);
                                    }
                                    Err(e) => {
                                        tracing::warn!(error = %e, path = %path.display(), "image skipped");
                                        continue;
                                    }
                                }
                            }
                            if let Some(bitmap) = state.images.get(path) {
                                target.DrawBitmap(
                                    bitmap,
                                    Some(&D2D_RECT_F {
                                        left: *x,
                                        top: *y,
                                        right: x + width,
                                        bottom: y + height,
                                    }),
                                    opacity.clamp(0.0, 1.0),
                                    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                    None,
                                );
                            }
                        }
                    }
                }
                if let Err(e) = target.EndDraw(None, None) {
                    // Standard D2D recovery: drop the target so the next
                    // paint recreates it (device-lost / stale target cases).
                    tracing::error!(error = %e, "EndDraw failed; dropping render target for recreation");
                    state.target = None;
                }
            }
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        state: &mut NativeWindow,
        target: &ID2D1HwndRenderTarget,
        content: &str,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        size: f32,
        color: Color,
    ) -> CoreResult<()> {
        unsafe {
            let dwrite = ensure_dwrite(state)?;
            let format = dwrite
                .CreateTextFormat(
                    w!("Segoe UI"),
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("en-US"),
                )
                .map_err(|e| err(format!("CreateTextFormat failed: {e}")))?;
            let wide: Vec<u16> = content.encode_utf16().collect();
            let layout = dwrite
                .CreateTextLayout(&wide, &format, width, height)
                .map_err(|e| err(format!("CreateTextLayout failed: {e}")))?;
            let brush = target
                .CreateSolidColorBrush(&color_to_d2d(color), None)
                .map_err(|e| err(format!("text brush failed: {e}")))?;
            target.DrawTextLayout(
                D2D_POINT_2F { x, y },
                &layout,
                &brush,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_options_are_titled_opaque() {
        let options = WindowOptions::default();
        assert_eq!(options.style, WindowStyle::Titled);
        assert_eq!(options.alpha, 255);
        assert!(!options.click_through);
    }

    #[test]
    fn borderless_helper_sets_style_and_size() {
        let options = WindowOptions::borderless(320, 200);
        assert_eq!(options.style, WindowStyle::Borderless);
        assert_eq!((options.width, options.height), (320, 200));
    }

    #[test]
    fn ellipse_shape_is_distinct() {
        assert_ne!(WindowShape::Ellipse, WindowShape::Rectangle);
        assert_eq!(WindowShape::Rounded { radius: 12.0 }, WindowShape::Rounded { radius: 12.0 });
    }
}

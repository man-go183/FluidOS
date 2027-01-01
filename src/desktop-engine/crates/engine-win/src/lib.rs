//! Native Windows window management and rendering.
//!
//! Build 1 scope: multiple windows, titled/borderless styles, rectangle /
//! rounded / elliptical window regions, layered transparency, click-through,
//! always-on-top, and Direct2D rendering (fills, text, images).
//! All HWNDs are owned on the calling UI thread (Win32 requirement).

use engine_core::{CoreError, CoreResult};
mod shape;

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

#[derive(Debug, Clone, PartialEq)]
pub enum WindowShape {
    Rectangle,
    Rounded { radius: f32 },
    Ellipse,
    /// Independent corner radii in pixels (top-left, top-right,
    /// bottom-right, bottom-left). Radii are clamped so adjacent corners
    /// never overlap on an edge.
    Corners {
        top_left: f32,
        top_right: f32,
        bottom_right: f32,
        bottom_left: f32,
    },
    /// Custom polygon mask. Points are normalized fractions (0..=1 of the
    /// window width/height), scaled to pixels when the region is applied —
    /// so the mask follows resizes. Fewer than 3 points means rectangle.
    Custom(Vec<(f32, f32)>),
}

/// DWM system backdrop material (Win11 `DWMWA_SYSTEMBACKDROP_TYPE`).
/// Only visible through transparent (alpha=0) pixels of the window
/// content; older Windows ignore it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackdropKind {
    Auto,
    None,
    /// Mica (DWMSBT_MAINWINDOW).
    MainWindow,
    /// Acrylic (DWMSBT_TRANSIENTWINDOW).
    TransientWindow,
    /// Tabbed (DWMSBT_TABBEDWINDOW).
    TabbedWindow,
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
    /// Optional DWM system backdrop material, applied at creation.
    pub backdrop: Option<BackdropKind>,
    /// Shaped-acrylic style, composition path only (DWM materials
    /// ignore these): tint color (alpha forced opaque; `backdrop_opacity`
    /// carries the strength), tint opacity 0..=1, Gaussian blur px.
    pub backdrop_tint: Color,
    pub backdrop_opacity: f32,
    pub backdrop_blur: f32,
    /// DirectComposition visual transform (translation + uniform scale
    /// about the window origin). DComp backend only; ignored otherwise.
    pub transform_x: f32,
    pub transform_y: f32,
    pub transform_scale: f32,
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
            backdrop: None,
            backdrop_tint: Color::new(10, 10, 14, 255),
            backdrop_opacity: 0.45,
            backdrop_blur: 16.0,
            transform_x: 0.0,
            transform_y: 0.0,
            transform_scale: 1.0,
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
    Text { content: String, x: f32, y: f32, width: f32, height: f32, size: f32, color: Color, opts: TextOptions },
    Image { path: std::path::PathBuf, x: f32, y: f32, width: f32, height: f32, opacity: f32 },
}

/// Native mouse cursor style for a window or a retained element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorStyle {
    Default,
    Arrow,
    Hand,
    Text,
    Wait,
    Crosshair,
    NotAllowed,
    SizeNS,
    SizeWE,
    SizeNESW,
    SizeNWSE,
    SizeAll,
    Help,
    /// Path to a `.cur` / `.ani` file, relative to the experience folder or absolute.
    Custom(String),
}

impl CursorStyle {
    pub fn from_name(name: &str) -> Self {
        match name {
            "arrow" | "default" => Self::Default,
            "pointer" | "hand" => Self::Hand,
            "text" | "ibeam" => Self::Text,
            "wait" => Self::Wait,
            "crosshair" => Self::Crosshair,
            "notAllowed" | "not-allowed" | "no" => Self::NotAllowed,
            "sizeNS" | "ns-resize" => Self::SizeNS,
            "sizeWE" | "ew-resize" => Self::SizeWE,
            "sizeNESW" | "nesw-resize" => Self::SizeNESW,
            "sizeNWSE" | "nwse-resize" => Self::SizeNWSE,
            "sizeAll" | "move" => Self::SizeAll,
            "help" => Self::Help,
            other if other.ends_with(".cur") || other.ends_with(".ani") => Self::Custom(other.to_string()),
            _ => Self::Default,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextAlign {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextVAlign {
    #[default]
    Top,
    Center,
    Bottom,
}

/// Typography options for a text draw call. `font` may name any installed
/// family or one registered with `loadFont`. `locale` is a BCP-47 tag.
#[derive(Debug, Clone, PartialEq)]
pub struct TextOptions {
    pub font: String,
    pub weight: u16,
    pub italic: bool,
    pub locale: String,
    pub align: TextAlign,
    pub valign: TextVAlign,
    pub wrap: bool,
    pub ellipsis: bool,
}

impl Default for TextOptions {
    fn default() -> Self {
        Self {
            font: "Segoe UI".to_string(),
            weight: 400,
            italic: false,
            locale: "en-US".to_string(),
            align: TextAlign::Left,
            valign: TextVAlign::Top,
            wrap: false,
            ellipsis: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ElementKind {
    #[default]
    Container,
    Rect,
    RoundedRect,
    Ellipse,
    Text,
    Image,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayoutDirection {
    #[default]
    None,
    Row,
    Column,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayoutAlign {
    #[default]
    Start,
    Center,
    End,
    Stretch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayoutJustify {
    #[default]
    Start,
    Center,
    End,
    SpaceBetween,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub direction: LayoutDirection,
    pub gap: f32,
    /// top, right, bottom, left
    pub padding: [f32; 4],
    pub align: LayoutAlign,
    pub justify: LayoutJustify,
    pub clip: bool,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            direction: LayoutDirection::None,
            gap: 0.0,
            padding: [0.0; 4],
            align: LayoutAlign::Start,
            justify: LayoutJustify::Start,
            clip: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Easing {
    #[default]
    EaseOut,
    Linear,
    EaseInOut,
}

impl Easing {
    pub fn apply(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Easing::Linear => t,
            Easing::EaseOut => 1.0 - (1.0 - t).powi(3),
            Easing::EaseInOut => t * t * (3.0 - 2.0 * t),
        }
    }
}

/// Description of one retained native UI element.
#[derive(Debug, Clone, PartialEq)]
pub struct ElementSpec {
    pub kind: ElementKind,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub radius: f32,
    pub fill: Option<Color>,
    pub opacity: f32,
    pub text: String,
    pub text_size: f32,
    pub text_opts: TextOptions,
    pub image: Option<std::path::PathBuf>,
    pub image_opacity: f32,
    pub cursor: CursorStyle,
    pub hover_fill: Option<Color>,
    pub hover_cursor: Option<CursorStyle>,
    /// Automatic tween duration (ms) for property changes and hover states.
    pub transition_ms: u32,
    pub easing: Easing,
    pub layout: Layout,
    pub clip: bool,
    pub visible: bool,
}

impl Default for ElementSpec {
    fn default() -> Self {
        Self {
            kind: ElementKind::Container,
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
            radius: 0.0,
            fill: None,
            opacity: 1.0,
            text: String::new(),
            text_size: 16.0,
            text_opts: TextOptions::default(),
            image: None,
            image_opacity: 1.0,
            cursor: CursorStyle::Default,
            hover_fill: None,
            hover_cursor: None,
            transition_ms: 0,
            easing: Easing::EaseOut,
            layout: Layout::default(),
            clip: false,
            visible: true,
        }
    }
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

/// Replace a window's shape/mask at runtime (re-applies immediately and on
/// later resizes). Custom points are normalized 0..=1 fractions.
pub fn set_window_shape(id: WindowId, shape: WindowShape) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::set_window_shape(id, shape)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, shape);
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

/// Animate a window's shape from its current shape to `shape` over
/// `duration_ms`. `duration_ms == 0` applies immediately.
pub fn set_window_shape_with_animation(
    id: WindowId,
    shape: WindowShape,
    duration_ms: u32,
    easing: Easing,
) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::set_window_shape_with_animation(id, shape, duration_ms, easing)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, shape, duration_ms, easing);
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

/// Set a window's DWM system backdrop material at runtime. Best-effort:
/// unsupported Windows versions simply ignore it.
pub fn set_backdrop(id: WindowId, backdrop: BackdropKind) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::set_backdrop(id, backdrop)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, backdrop);
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

/// Update shaped-acrylic style knobs (tint/opacity live; blur rebuilds
/// the engine). Composition path only; see platform::set_backdrop_style.
pub fn set_backdrop_style(
    id: WindowId,
    tint: Option<Color>,
    opacity: Option<f32>,
    blur: Option<f32>,
) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::set_backdrop_style(id, tint, opacity, blur)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, tint, opacity, blur);
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

/// Set a DComp window's visual transform (translation + uniform scale).
/// DComp only; HWND-backend windows have no visual tree to transform.
pub fn set_window_transform(id: WindowId, x: f32, y: f32, scale: f32) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::set_window_transform(id, x, y, scale)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, x, y, scale);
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

/// Set the native mouse cursor for a window (arrow/hand/text/custom .cur...).
pub fn set_cursor(id: WindowId, style: CursorStyle) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::set_cursor(id, style)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, style);
        Ok(())
    }
}

/// Register a private font file (`.ttf`/`.otf`) for DirectWrite/Direct2D
/// text rendering in this process. `family` is the name JS passes to `text()`.
pub fn load_font(path: &std::path::Path, family: &str) -> CoreResult<()> {
    #[cfg(windows)]
    {
        platform::load_font(path, family)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, family);
        Ok(())
    }
}

/// Measure the rendered width/height of a string with the given font options.
pub fn measure_text(content: &str, size: f32, width: f32, height: f32, opts: &TextOptions) -> CoreResult<(f32, f32)> {
    #[cfg(windows)]
    {
        platform::measure_text(content, size, width, height, opts)
    }
    #[cfg(not(windows))]
    {
        let _ = (content, size, width, height, opts);
        Ok((0.0, 0.0))
    }
}

/// Coalesced repaint of all windows, called once per vsync frame by the JS tick.
pub fn repaint_all() {
    #[cfg(windows)]
    {
        platform::repaint_all();
    }
}

/// Dynamic property value for retained native UI elements.
#[derive(Debug, Clone, PartialEq)]
pub enum UiValue {
    Num(f32),
    Color(Color),
    Text(String),
    Bool(bool),
    Cursor(CursorStyle),
    LayoutDirection(LayoutDirection),
    LayoutAlign(LayoutAlign),
    LayoutJustify(LayoutJustify),
    Easing(Easing),
}

pub fn ui_create(id: WindowId, parent: u64, spec: ElementSpec) -> CoreResult<u64> {
    #[cfg(windows)]
    { platform::ui_create(id, parent, spec) }
    #[cfg(not(windows))]
    { let _ = (id, parent, spec); Ok(1) }
}

pub fn ui_append(id: WindowId, parent: u64, child: u64) -> CoreResult<()> {
    #[cfg(windows)]
    { platform::ui_append(id, parent, child) }
    #[cfg(not(windows))]
    { let _ = (id, parent, child); Ok(()) }
}

pub fn ui_remove(id: WindowId, el: u64) -> CoreResult<()> {
    #[cfg(windows)]
    { platform::ui_remove(id, el) }
    #[cfg(not(windows))]
    { let _ = (id, el); Ok(()) }
}

pub fn ui_set(id: WindowId, el: u64, prop: &str, value: UiValue) -> CoreResult<()> {
    #[cfg(windows)]
    { platform::ui_set(id, el, prop, value) }
    #[cfg(not(windows))]
    { let _ = (id, el, prop, value); Ok(()) }
}

pub fn ui_animate(id: WindowId, el: u64, prop: &str, to: UiValue, duration_ms: u32, easing: Easing) -> CoreResult<()> {
    #[cfg(windows)]
    { platform::ui_animate(id, el, prop, to, duration_ms, easing) }
    #[cfg(not(windows))]
    { let _ = (id, el, prop, to, duration_ms, easing); Ok(()) }
}

/// Advance all active retained-UI animations on this thread. Returns true if
/// any animation is still running (caller should keep painting).
pub fn ui_step(now_ms: u64) -> bool {
    #[cfg(windows)]
    { platform::ui_step(now_ms) }
    #[cfg(not(windows))]
    { let _ = now_ms; false }
}

/// Begin a native mouse-drag move of a window from its current cursor
/// position (call from a `mouseDown` handler to drag a borderless window).
pub fn start_drag(id: WindowId) -> CoreResult<()> {
    #[cfg(windows)]
    { platform::start_drag(id) }
    #[cfg(not(windows))]
    {
        let _ = id;
        Err(CoreError::Message("engine-win currently supports Windows only".to_string()))
    }
}

/// Hit-test the retained UI tree and update hover state / native cursor.
/// Returns the element id under the pointer, if any.
pub fn ui_hover(id: WindowId, x: i32, y: i32) -> CoreResult<Option<u64>> {
    #[cfg(windows)]
    { platform::ui_hover(id, x, y) }
    #[cfg(not(windows))]
    { let _ = (id, x, y); Ok(None) }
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

/// Paint timing for the calling process's windows (profiling).
/// `frame_ms` = last paint duration, `fps` = exponential moving
/// average of paints per second, `frames` = total paints.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameStats {
    pub frame_ms: f64,
    pub fps: f64,
    pub frames: u64,
}

pub fn frame_stats() -> FrameStats {
    #[cfg(windows)]
    {
        platform::frame_stats()
    }
    #[cfg(not(windows))]
    {
        FrameStats { frame_ms: 0.0, fps: 0.0, frames: 0 }
    }
}

/// Set once the last visible window is destroyed (quit requested).
/// The message loop exits via WM_QUIT; runtime heartbeat threads
/// also poll this as a backstop so a lost WM_QUIT cannot leave a
/// windowless process lingering.
pub fn quit_requested() -> bool {
    #[cfg(windows)]
    {
        platform::quit_requested()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Disable/enable quitting when the last visible window is destroyed.
/// Runtime mode disables it so the JS lifecycle decision (stay alive
/// headless vs exit) can be made on a tick after the last close.
pub fn set_quit_on_last_window_close(enabled: bool) {
    #[cfg(windows)]
    {
        platform::set_quit_on_last_window_close(enabled)
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
    }
}

/// Ask the message loop to quit (call from the loop thread, e.g. a tick).
pub fn request_quit() {
    #[cfg(windows)]
    {
        platform::request_quit()
    }
}

/// Number of currently existing visible windows (loop thread).
pub fn visible_window_count() -> usize {
    #[cfg(windows)]
    {
        platform::visible_window_count()
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// One retained element of a window, derived from its draw commands.
/// This is the element model the UIA provider exposes: the window
/// root plus one element per content-bearing command (text/image).
/// Fill commands are pure paint and produce no element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiElementKind {
    Window,
    Text,
    Image,
}

impl UiElementKind {
    /// UIA ControlType ids (UIA_WindowControlTypeId etc.).
    pub fn control_type_id(self) -> i32 {
        match self {
            UiElementKind::Window => 50032,
            UiElementKind::Text => 50020,
            UiElementKind::Image => 50021,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiElement {
    pub kind: UiElementKind,
    pub name: String,
    /// Client-area rectangle in DIPs as drawn.
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Derive the element list for a window from its current commands:
/// index 0 is always the window root (name = window title), then one
/// element per Text/Image command in draw order.
pub fn elements_from_commands(commands: &[DrawCommand], window_title: &str) -> Vec<UiElement> {
    let mut elements = vec![UiElement {
        kind: UiElementKind::Window,
        name: window_title.to_string(),
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    }];
    for command in commands {
        match command {
            DrawCommand::Text { content, x, y, width, height, .. } => {
                elements.push(UiElement {
                    kind: UiElementKind::Text,
                    name: content.clone(),
                    x: *x,
                    y: *y,
                    width: *width,
                    height: *height,
                });
            }
            DrawCommand::Image { path, x, y, width, height, .. } => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                elements.push(UiElement {
                    kind: UiElementKind::Image,
                    name,
                    x: *x,
                    y: *y,
                    width: *width,
                    height: *height,
                });
            }
            _ => {}
        }
    }
    elements
}

/// Current retained elements of a window (`None` if it doesn't exist).
pub fn elements_of(id: WindowId) -> Option<Vec<UiElement>> {
    #[cfg(windows)]
    {
        platform::elements_of(id)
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
    /// WM_SETTINGCHANGE broadcast (e.g. Windows light/dark toggle
    /// arrives as "ImmersiveColorSet"); handled by the supervisor
    /// to follow the system theme live.
    SettingChange,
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

/// Register a global hotkey for a window: `hotkey_id` is the caller-chosen
/// id echoed back in UiEvent::key_code, `modifiers` is a
/// HOT_KEY_MODIFIERS bitmask (MOD_CONTROL=2, MOD_ALT=1, MOD_SHIFT=4,
/// MOD_WIN=8), `vk` a virtual-key code. Fires as UiEventKind::HotKey.
pub fn register_hotkey(id: WindowId, hotkey_id: i32, modifiers: u32, vk: u32) -> CoreResult<()> {
    #[cfg(windows)]
    return platform::register_hotkey(id, hotkey_id, modifiers, vk);
    #[cfg(not(windows))]
    {
        let _ = (id, hotkey_id, modifiers, vk);
        Ok(())
    }
}

/// Unregister a global hotkey previously registered for a window.
pub fn unregister_hotkey(id: WindowId, hotkey_id: i32) -> CoreResult<()> {
    #[cfg(windows)]
    return platform::unregister_hotkey(id, hotkey_id);
    #[cfg(not(windows))]
    {
        let _ = (id, hotkey_id);
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use super::{
        elements_from_commands, Color, CoreError, CoreResult, CursorStyle, DrawCommand, DropScriptHandler,
        Easing, ElementKind, ElementSpec, FrameStats, LayoutAlign, LayoutDirection,
        LayoutJustify, TestReport, TickHandler, UiElement, UiElementKind, UiEvent,
        UiEventHandler, UiValue, BackdropKind, TextAlign, TextOptions, TextVAlign,
        UiEventKind, WindowId, WindowOptions, WindowShape, WindowStateInfo, WindowStyle,
    };
    use std::cell::{Cell, RefCell};
    use std::collections::{HashMap, VecDeque};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use windows::core::{s, w, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, LPARAM, LRESULT, POINT, RECT, WPARAM, HWND};
    use windows::Win32::Graphics::Direct2D::{
        D2D1CreateFactory, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_DRAW_TEXT_OPTIONS_NONE,
        D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_HWND_RENDER_TARGET_PROPERTIES,
        D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_ROUNDED_RECT, ID2D1Bitmap,
        ID2D1Factory, ID2D1HwndRenderTarget, ID2D1RenderTarget,
    };
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D1_COLOR_F, D2D_POINT_2F, D2D_RECT_F, D2D_SIZE_U,
    };
    use windows::Win32::Graphics::DirectWrite::{
        DWriteCreateFactory, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL,
        DWRITE_FONT_STYLE_ITALIC, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
        DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_FAR, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
        DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_NO_WRAP,
        DWRITE_WORD_WRAPPING_WRAP, IDWriteFactory, IDWriteTextFormat,
    };
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Device, D3D11_SDK_VERSION,
    };
    use windows::Win32::Graphics::DirectComposition::{
        DCompositionCreateDevice, IDCompositionDevice,
        IDCompositionTarget, IDCompositionVisual,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_PRESENT, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        DXGI_SCALING_NONE, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory2, IDXGISurface,
        IDXGISwapChain1,
    };
    use windows::core::Interface as _;
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateEllipticRgn, CreatePolygonRgn, CreateRoundRectRgn, EndPaint,
        AddFontResourceExW, FR_PRIVATE, InvalidateRect, PAINTSTRUCT, RemoveFontResourceExW,
        SetWindowRgn, UpdateWindow, WINDING,
    };
    use windows::Win32::Graphics::Dwm::{
        DwmEnableBlurBehindWindow, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
        DWMSBT_AUTO, DWMSBT_MAINWINDOW,
        DWMSBT_NONE, DWMSBT_TABBEDWINDOW, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
        DWM_BB_ENABLE, DWM_BLURBEHIND, DWM_SYSTEMBACKDROP_TYPE,
    };
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
        WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
    use windows::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    use windows::Win32::UI::Controls::MARGINS;
    use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
    use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
        GetCursorPos, GetMessageW, GetWindowRect,
        GetWindowLongPtrW, PostQuitMessage, RegisterClassW, SetLayeredWindowAttributes, SetTimer,
        SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, CS_DBLCLKS, CS_HREDRAW,
        CS_VREDRAW,
        GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOPMOST, LWA_ALPHA, MSG, SW_SHOW, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WINDOW_EX_STYLE, WM_CHAR, WM_DESTROY,
        WM_CANCELMODE, WM_CAPTURECHANGED, WM_CLOSE, WM_DROPFILES, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP,
        WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP,
        SW_HIDE, WM_ERASEBKGND, WM_SETCURSOR, WM_SIZE, WM_TIMER, WNDCLASSW,
        WS_EX_APPWINDOW, WS_EX_LAYERED,
        WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
        LoadCursorFromFileW, LoadCursorW, SetCursor, HCURSOR,
        IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO,
        IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS};

    mod test_runner;
    mod uia;
    mod acrylic;
    mod ui;
    pub use test_runner::run_test_file;

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    #[derive(Clone)]
    struct ShapeAnim {
        from: WindowShape,
        to: WindowShape,
        start_ms: u64,
        duration_ms: u32,
        easing: Easing,
    }

    #[derive(Clone, Copy)]
    struct DragState {
        start_cursor: (i32, i32),
        start_pos: (i32, i32),
    }

    struct NativeWindow {
        #[allow(dead_code)]
        id: WindowId,
        hwnd: HWND,
        options: WindowOptions,
        commands: Vec<DrawCommand>,
        width: u32,
        height: u32,
        /// Active 2D render target (HWND or DXGI-surface). All draw
        /// calls go through the `ID2D1RenderTarget` interface.
        target: Option<ID2D1RenderTarget>,
        /// HWND target kept separately: only it exposes `Resize`.
        hwnd_target: Option<ID2D1HwndRenderTarget>,
        /// DirectComposition surface when the dcomp backend is active.
        dcomp: Option<Box<DcompSurface>>,
        /// Set after a failed DComp attempt: fall back to HWND for good.
        dcomp_failed: bool,
        /// Composition-shaped acrylic backdrop (rounded windows only).
        /// While set, content renders into a composition swapchain
        /// sprite inside the acrylic tree (the window has no redirection
        /// bitmap, so an HWND target would present to nowhere); no
        /// DirectComposition surface, no HWND region.
        acrylic: Option<acrylic::AcrylicEngine>,
        dwrite: Option<IDWriteFactory>,
        images: HashMap<PathBuf, ID2D1Bitmap>,
        /// Native cursor currently selected for this window.
        cursor: Option<HCURSOR>,
        /// Cached DirectWrite formats (font/size/weight/italic/locale/alignment/wrap).
        text_formats: HashMap<(String, u32, u16, bool, String, u8), IDWriteTextFormat>,
        /// Retained native element tree (layout, clipping, hover, animations).
        ui: ui::UiTree,
        /// In-flight window-shape morph (stepped by `ui_step`).
        shape_anim: Option<ShapeAnim>,
        /// Active native window drag started by `start_drag`.
        drag: Option<DragState>,
    }

    /// Live DirectComposition objects for one window. Kept alive for
    /// the window's lifetime; dropping them tears the visual down.
    #[allow(dead_code)]
    struct DcompSurface {
        _d3d_device: ID3D11Device,
        _dxgi_factory: IDXGIFactory2,
        /// DirectComposition objects; None for acrylic content surfaces
        /// (their visual lives in the Composition tree instead).
        device: Option<IDCompositionDevice>,
        _target: Option<IDCompositionTarget>,
        _visual: Option<IDCompositionVisual>,
        swapchain: IDXGISwapChain1,
        d2d_factory: ID2D1Factory,
    }

    // Frame stats are process-wide atomics (not thread-local): the
    // runtime heartbeat thread reads them while the UI thread paints.
    static FRAME_MS_BITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static FRAME_FPS_BITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static FRAME_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    // Set when the last visible window is destroyed. The message loop
    // also exits via WM_QUIT, but runtime heartbeat threads poll this
    // as a backstop: if the quit message never lands, a windowless
    // process would otherwise linger until stopped/killed.
    static QUIT_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    pub fn quit_requested() -> bool {
        QUIT_REQUESTED.load(Ordering::SeqCst)
    }

    static QUIT_ON_LAST_CLOSE: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(true);

    pub fn set_quit_on_last_window_close(enabled: bool) {
        QUIT_ON_LAST_CLOSE.store(enabled, Ordering::SeqCst);
    }

    pub fn request_quit() {
        unsafe {
            PostQuitMessage(0);
        }
    }

    pub fn visible_window_count() -> usize {
        WINDOWS.with(|cell| {
            cell.borrow()
                .values()
                .filter(|s| s.options.visible)
                .count()
        })
    }

    fn record_frame(elapsed: std::time::Duration) {
        let ms = elapsed.as_secs_f64() * 1000.0;
        let instant_fps = if ms > 0.0 { 1000.0 / ms } else { 0.0 };
        let prev_fps = f64::from_bits(FRAME_FPS_BITS.load(Ordering::SeqCst));
        let blended = if prev_fps <= 0.0 {
            instant_fps
        } else {
            prev_fps * 0.9 + instant_fps * 0.1
        };
        FRAME_MS_BITS.store(ms.to_bits(), Ordering::SeqCst);
        FRAME_FPS_BITS.store(blended.to_bits(), Ordering::SeqCst);
        FRAME_COUNT.fetch_add(1, Ordering::SeqCst);
    }

    pub fn frame_stats() -> FrameStats {
        FrameStats {
            frame_ms: f64::from_bits(FRAME_MS_BITS.load(Ordering::SeqCst)),
            fps: f64::from_bits(FRAME_FPS_BITS.load(Ordering::SeqCst)),
            frames: FRAME_COUNT.load(Ordering::SeqCst),
        }
    }

    /// Retained elements for a window state (root sizes filled in).
    fn elements_for_state(state: &NativeWindow) -> Vec<UiElement> {
        let mut elements = elements_from_commands(&state.commands, &state.options.title);
        if let Some(root) = elements.first_mut() {
            root.width = state.width as f32;
            root.height = state.height as f32;
        }
        elements
    }

    pub fn elements_of(id: WindowId) -> Option<Vec<UiElement>> {
        WINDOWS.with(|cell| {
            cell.borrow().get(&id).map(|state| elements_for_state(state))
        })
    }

    /// Retained elements looked up by HWND (used by the UIA provider).
    pub fn elements_of_hwnd(hwnd: HWND) -> Option<Vec<UiElement>> {
        WINDOWS.with(|cell| {
            cell.borrow()
                .values()
                .find(|s| s.hwnd == hwnd)
                .map(|state| elements_for_state(state))
        })
    }

    /// Whether the environment selects the DComp backend for
    /// experience windows (`FLUIDOS_RENDER_BACKEND=dcomp`). The host
    /// sets this in runtime children from Settings; default is HWND.
    fn dcomp_wanted() -> bool {
        std::env::var("FLUIDOS_RENDER_BACKEND")
            .map(|v| v.eq_ignore_ascii_case("dcomp"))
            .unwrap_or(false)
    }

    thread_local! {
        static WINDOWS: RefCell<HashMap<WindowId, NativeWindow>> = RefCell::new(HashMap::new());
        static CLASS_REGISTERED: RefCell<bool> = const { RefCell::new(false) };
        static EVENT_HANDLER: RefCell<Option<UiEventHandler>> = const { RefCell::new(None) };
        static TICK_HANDLER: RefCell<Option<TickHandler>> = const { RefCell::new(None) };
        static DROP_SCRIPT_HANDLER: RefCell<Option<DropScriptHandler>> = const { RefCell::new(None) };
        static CLOSE_VETO_HANDLER: RefCell<Option<super::CloseVetoHandler>> = const { RefCell::new(None) };
        // Re-entrancy queue for UI events: handlers run with the
        // EVENT_HANDLER borrow held, and modal loops entered from a
        // handler (TrackPopupMenuEx, GetOpenFileNameW) pump further
        // window messages back into window_proc on the same thread.
        // Dispatching those re-entrantly would panic on the borrow
        // (tray-menu hang). Events arriving mid-dispatch are queued
        // and drained by the outermost dispatch call instead.
        static EVENT_QUEUE: RefCell<VecDeque<super::UiEvent>> = RefCell::new(VecDeque::new());
        static EVENT_DISPATCHING: Cell<bool> = const { Cell::new(false) };
        static TICK_DISPATCHING: Cell<bool> = const { Cell::new(false) };
        static TICK_PENDING: Cell<bool> = const { Cell::new(false) };
        static CUSTOM_CURSORS: RefCell<HashMap<String, HCURSOR>> = RefCell::new(HashMap::new());
        static LOADED_FONTS: RefCell<Vec<(PathBuf, String)>> = RefCell::new(Vec::new());
    }

    fn err(message: impl Into<String>) -> CoreError {
        CoreError::Message(message.into())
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

    fn apply_shape(hwnd: HWND, options: &WindowOptions, width: u32, height: u32, dilate: bool) {
        // With `dilate`, the region is the shape grown by 1px on every
        // side. The composition clip/mask edge is anti-aliased with a
        // ~1px blended fringe just OUTSIDE the nominal boundary; an
        // exact-fit region hard-cuts that fringe off (staircase
        // edges). Dilating lets the fringe display (smooth edge) while
        // everything beyond — rectangle corners included — stays
        // excluded and click-through. Cost: the outermost 1px ring is
        // clickable instead of pass-through. Dilation is ONLY correct
        // when the composition acrylic engine owns the edge: HWND and
        // DWM-fallback rendering have no fringe, and the extra band
        // would show their bare surface (white ring).
        let d: i32 = if dilate { 1 } else { 0 };
        unsafe {
            match &options.shape {
                WindowShape::Rectangle => {
                    SetWindowRgn(hwnd, None, true);
                }
                WindowShape::Rounded { radius } => {
                    let diameter = (((*radius) * 2.0).ceil() as i32).max(1) + 2 * d;
                    let region = CreateRoundRectRgn(
                        -d,
                        -d,
                        width as i32 + 1 + d,
                        height as i32 + 1 + d,
                        diameter,
                        diameter,
                    );
                    SetWindowRgn(hwnd, region, true);
                }
                WindowShape::Ellipse => {
                    let region =
                        CreateEllipticRgn(-d, -d, width as i32 + 1 + d, height as i32 + 1 + d);
                    SetWindowRgn(hwnd, region, true);
                }
                WindowShape::Corners { .. } => {
                    if let Some(points) = crate::shape::shape_polygon(&options.shape, width, height) {
                        let pts = if dilate {
                            dilate_polygon(&points, width, height)
                        } else {
                            points
                                .iter()
                                .map(|(fx, fy)| POINT {
                                    x: (fx * width as f32).round() as i32,
                                    y: (fy * height as f32).round() as i32,
                                })
                                .collect()
                        };
                        let region = CreatePolygonRgn(&pts, WINDING);
                        SetWindowRgn(hwnd, region, true);
                    } else {
                        SetWindowRgn(hwnd, None, true);
                    }
                }
                WindowShape::Custom(points) => {
                    if points.len() >= 3 {
                        let pts = if dilate {
                            dilate_polygon(points, width, height)
                        } else {
                            points
                                .iter()
                                .map(|(fx, fy)| POINT {
                                    x: (fx * width as f32).round() as i32,
                                    y: (fy * height as f32).round() as i32,
                                })
                                .collect()
                        };
                        let region = CreatePolygonRgn(&pts, WINDING);
                        SetWindowRgn(hwnd, region, true);
                    } else {
                        SetWindowRgn(hwnd, None, true);
                    }
                }
            }
        }
    }

    /// Polygon points (normalized) expanded outward by 1px: each edge
    /// is offset along its outward normal (away from the centroid) and
    /// adjacent offset edges are intersected at the new vertices.
    /// Miter displacement is clamped to 3px so acute corners cannot
    /// spike. See apply_shape for why the region is dilated.
    fn dilate_polygon(points: &[(f32, f32)], width: u32, height: u32) -> Vec<POINT> {
        let px: Vec<(f32, f32)> = points
            .iter()
            .map(|(fx, fy)| (*fx * width as f32, *fy * height as f32))
            .collect();
        let n = px.len();
        let cen = (
            px.iter().map(|p| p.0).sum::<f32>() / n as f32,
            px.iter().map(|p| p.1).sum::<f32>() / n as f32,
        );
        let mut normals: Vec<(f32, f32)> = Vec::with_capacity(n);
        for i in 0..n {
            let a = px[i];
            let b = px[(i + 1) % n];
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let len = (dx * dx + dy * dy).sqrt().max(1e-6);
            let (mut nx, mut ny) = (-dy / len, dx / len);
            let mid = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
            if (mid.0 - cen.0) * nx + (mid.1 - cen.1) * ny < 0.0 {
                nx = -nx;
                ny = -ny;
            }
            normals.push((nx, ny));
        }
        let mut out: Vec<POINT> = Vec::with_capacity(n);
        for i in 0..n {
            let prev = (i + n - 1) % n;
            let (p1, n1) = (px[prev], normals[prev]);
            let (p2, n2) = (px[i], normals[i]);
            let d1 = (-n1.1, n1.0);
            let d2 = (-n2.1, n2.0);
            let a1 = (p1.0 + n1.0, p1.1 + n1.1);
            let a2 = (p2.0 + n2.0, p2.1 + n2.1);
            let denom = d1.0 * d2.1 - d1.1 * d2.0;
            let mut v = if denom.abs() > 1e-9 {
                let t = ((a2.0 - a1.0) * d2.1 - (a2.1 - a1.1) * d2.0) / denom;
                (a1.0 + d1.0 * t, a1.1 + d1.1 * t)
            } else {
                (px[i].0 + n1.0 + n2.0, px[i].1 + n1.1 + n2.1)
            };
            // Clamp miter spikes at acute corners.
            let disp = (v.0 - px[i].0, v.1 - px[i].1);
            let dlen = (disp.0 * disp.0 + disp.1 * disp.1).sqrt();
            if dlen > 3.0 {
                let s = 3.0 / dlen;
                v = (px[i].0 + disp.0 * s, px[i].1 + disp.1 * s);
            }
            out.push(POINT {
                x: v.0.round() as i32,
                y: v.1.round() as i32,
            });
        }
        out
    }

    // Win10 acrylic: SetWindowCompositionAttribute (undocumented user32
    // export, absent from the windows crate and from user32.lib, so it is
    // resolved at runtime via LoadLibraryW/GetProcAddress instead of linked.
    type SetWindowCompositionAttributeFn = unsafe extern "system" fn(
        HWND,
        *const WinCompAttrData,
    ) -> windows::Win32::Foundation::BOOL;

    fn set_window_composition_attribute(hwnd: HWND, data: &WinCompAttrData) -> bool {
        static FN: std::sync::OnceLock<Option<SetWindowCompositionAttributeFn>> =
            std::sync::OnceLock::new();
        let f = FN.get_or_init(|| unsafe {
            let Ok(lib) = LoadLibraryW(w!("user32.dll")) else {
                return None;
            };
            let Some(p) = GetProcAddress(lib, s!("SetWindowCompositionAttribute")) else {
                return None;
            };
            Some(std::mem::transmute_copy::<_, SetWindowCompositionAttributeFn>(&p))
        });
        match f {
            Some(f) => {
                let result = unsafe { f(hwnd, data) };
                result.0 != 0
            }
            None => false,
        }
    }

    #[repr(C)]
    struct AccentPolicy {
        accent_state: u32,
        accent_flags: u32,
        gradient_color: u32,
        animation_id: u32,
    }

    #[repr(C)]
    struct WinCompAttrData {
        attribute: u32,
        data: *const core::ffi::c_void,
        size_of_data: u32,
    }

    fn apply_backdrop(hwnd: HWND, backdrop: BackdropKind) -> CoreResult<()> {
        let value: DWM_SYSTEMBACKDROP_TYPE = match backdrop {
            BackdropKind::Auto => DWMSBT_AUTO,
            BackdropKind::None => DWMSBT_NONE,
            BackdropKind::MainWindow => DWMSBT_MAINWINDOW,
            BackdropKind::TransientWindow => DWMSBT_TRANSIENTWINDOW,
            BackdropKind::TabbedWindow => DWMSBT_TABBEDWINDOW,
        };
        let attr_result = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE,
                &value as *const DWM_SYSTEMBACKDROP_TYPE as *const core::ffi::c_void,
                std::mem::size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32,
            )
        };
        // Win10 path: blur-behind only applies inside the glass frame, and
        // borderless windows have none until it is extended into the client
        // area (-1 on all sides = whole client). Kind::None retracts it.
        let margins: MARGINS = if backdrop == BackdropKind::None {
            MARGINS::default()
        } else {
            MARGINS {
                cxLeftWidth: -1,
                cxRightWidth: -1,
                cyTopHeight: -1,
                cyBottomHeight: -1,
            }
        };
        let glass_result = unsafe { DwmExtendFrameIntoClientArea(hwnd, &margins) };
        // Legacy blur-behind alongside: the system-backdrop attribute is
        // Win11-only and ignored elsewhere; blur-behind (whole window,
        // hRgnBlur = null) is the pre-Win11 mechanism. Kind::None disables.
        let blur = DWM_BLURBEHIND {
            dwFlags: DWM_BB_ENABLE,
            fEnable: windows::Win32::Foundation::BOOL(if backdrop == BackdropKind::None { 0 } else { 1 }),
            hRgnBlur: windows::Win32::Graphics::Gdi::HRGN::default(),
            fTransitionOnMaximized: windows::Win32::Foundation::BOOL(0),
        };
        // Accent acrylic (Win10): state 4 = ACCENT_ENABLE_ACRYLICBLURBEHIND,
        // flags 2, gradient_color = AARRGGBB tint (0x99 alpha black).
        // Kind::None disables (state 0).
        let accent = AccentPolicy {
            accent_state: if backdrop == BackdropKind::None { 0 } else { 4 },
            accent_flags: if backdrop == BackdropKind::None { 0 } else { 2 },
            gradient_color: if backdrop == BackdropKind::None { 0 } else { 0x99000000 },
            animation_id: 0,
        };
        let accent_data = WinCompAttrData {
            attribute: 19, // WCA_ACCENT_POLICY
            data: &accent as *const AccentPolicy as *const core::ffi::c_void,
            size_of_data: std::mem::size_of::<AccentPolicy>() as u32,
        };
        let accent_ok = set_window_composition_attribute(hwnd, &accent_data);
        let blur_result = unsafe { DwmEnableBlurBehindWindow(hwnd, &blur) };
        tracing::info!(
            backdrop_attr_ok = attr_result.is_ok(),
            backdrop_attr_err = ?attr_result.as_ref().err().map(|e| e.to_string()),
            glass_frame_ok = glass_result.is_ok(),
            glass_frame_err = ?glass_result.as_ref().err().map(|e| e.to_string()),
            blur_behind_ok = blur_result.is_ok(),
            accent_ok = accent_ok,
            "backdrop applied"
        );
        if attr_result.is_ok() || blur_result.is_ok() || accent_ok {
            Ok(())
        } else {
            Err(err(format!(
                "DwmSetWindowAttribute(system backdrop) failed: {:?}", 
                attr_result.err()
            )))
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
                    // ~60 Hz pacing; DComp Present(1) syncs to vsync when active.
                    SetTimer(None, 1, 16, None);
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
        EVENT_QUEUE.with(|queue| {
            queue.borrow_mut().push_back(UiEvent { window_id: id, kind, x, y, button, key_code, ch });
        });
        if EVENT_DISPATCHING.get() {
            // Re-entrant arrival (modal loop): the outermost dispatch
            // drains the queue when its handler returns.
            return;
        }
        EVENT_DISPATCHING.set(true);
        loop {
            let next = EVENT_QUEUE.with(|queue| queue.borrow_mut().pop_front());
            let Some(ev) = next else { break };
            EVENT_HANDLER.with(|cell| {
                if let Some(handler) = cell.borrow_mut().as_mut() {
                    handler(ev);
                }
            });
        }
        EVENT_DISPATCHING.set(false);
    }

    fn invoke_tick() {
        if TICK_DISPATCHING.get() {
            // WM_TIMER arrived from a modal loop pumped inside the tick
            // handler: run one more pass after it returns.
            TICK_PENDING.set(true);
            return;
        }
        TICK_DISPATCHING.set(true);
        loop {
            TICK_PENDING.set(false);
            TICK_HANDLER.with(|cell| {
                if let Some(handler) = cell.borrow_mut().as_mut() {
                    handler();
                }
            });
            if !TICK_PENDING.get() {
                break;
            }
        }
        TICK_DISPATCHING.set(false);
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
            // Only windows whose presentation Composition will own may
            // carry WS_EX_NOREDIRECTIONBITMAP: shaped-acrylic windows
            // (composition tree) or the DComp backend. HWND-backend
            // windows MUST keep their redirection bitmap, otherwise the
            // HWND target draws to a surface DWM never displays (window
            // shows the default white rect with content behind it).
            if shaped_acrylic_wanted(options, options.width.max(1) as u32, options.height.max(1) as u32) || dcomp_wanted() {
                ex_style |= WS_EX_NOREDIRECTIONBITMAP;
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
                hwnd_target: None,
                dcomp: None,
                dcomp_failed: false,
                acrylic: None,
                dwrite: None,
                images: HashMap::new(),
                cursor: None,
                text_formats: HashMap::new(),
                ui: ui::UiTree::new(),
                shape_anim: None,
                drag: None,
            };
            WINDOWS.with(|cell| {
                cell.borrow_mut().insert(id, state);
            });

            DragAcceptFiles(hwnd, true);
            if shaped_acrylic_wanted(options, options.width.max(1) as u32, options.height.max(1) as u32) {
                WINDOWS.with(|cell| {
                    if let Some(state) = cell.borrow_mut().get_mut(&id) {
                        refresh_acrylic(state);
                    }
                });
            }
            let acrylic_on = WINDOWS.with(|cell| {
                cell.borrow().get(&id).map(|s| s.acrylic.is_some()).unwrap_or(false)
            });
            // The window REGION always carries the shape (shape-only
            // bounds: no transparent rectangle corners, clicks outside
            // the shape pass through), whether or not the Composition
            // acrylic engine supplies the backdrop inside it.
            apply_shape(hwnd, options, state_width(id), state_height(id), acrylic_on);
            if !acrylic_on {
                if let Some(backdrop) = options.backdrop {
                    if let Err(e) = apply_backdrop(hwnd, backdrop) {
                        tracing::warn!(window_id = id.0, "system backdrop not applied: {e}");
                    }
                }
            }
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

    pub fn register_hotkey(id: WindowId, hotkey_id: i32, modifiers: u32, vk: u32) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        unsafe {
            RegisterHotKey(hwnd, hotkey_id, HOT_KEY_MODIFIERS(modifiers), vk)
                .map_err(|e| err(format!("RegisterHotKey failed: {e}")))?;
        }
        Ok(())
    }

    pub fn unregister_hotkey(id: WindowId, hotkey_id: i32) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        unsafe {
            UnregisterHotKey(hwnd, hotkey_id)
                .map_err(|e| err(format!("UnregisterHotKey failed: {e}")))?;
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

    /// Acrylic is served by the Composition engine (acrylic.rs)
    /// instead of DWM: DWM backdrop falls back to a flat white tint
    /// whenever a window region is present, and only the engine
    /// honours user tint/opacity/blur knobs. Scope: acrylic backdrop,
    /// opaque window alpha, not click-through, any shape (rectangle
    /// included — ClipSpec::Rect is the unclipped engine). DWM stays
    /// as the fallback when engine creation fails (refresh_acrylic).
    fn shaped_acrylic_wanted(options: &WindowOptions, width: u32, height: u32) -> bool {
        matches!(options.backdrop, Some(BackdropKind::TransientWindow))
            && options.alpha == 255
            && !options.click_through
            && acrylic_clip_spec(&options.shape, width, height).is_some()
    }

    /// The Composition clip for a shape. Every shape has a spec now
    /// (rectangle included); None only for degenerate custom polygons
    /// (<3 points), which keep the DWM path.
    fn acrylic_clip_spec(shape: &WindowShape, width: u32, height: u32) -> Option<acrylic::ClipSpec> {
        match shape {
            WindowShape::Rectangle => Some(acrylic::ClipSpec::Rect),
            WindowShape::Rounded { radius } => Some(acrylic::ClipSpec::Rounded(*radius)),
            WindowShape::Ellipse => Some(acrylic::ClipSpec::Ellipse),
            WindowShape::Corners { .. } => {
                crate::shape::shape_polygon(shape, width, height).map(acrylic::ClipSpec::Custom)
            }
            WindowShape::Custom(points) if points.len() >= 3 => {
                Some(acrylic::ClipSpec::Custom(points.clone()))
            }
            _ => None,
        }
    }

    /// Attaches/detaches/resizes the Composition acrylic engine to match
    /// the window's current options. Attach failure keeps the DWM path.
    fn refresh_acrylic(state: &mut NativeWindow) {
        let want_spec = if shaped_acrylic_wanted(&state.options, state.width, state.height) {
            acrylic_clip_spec(&state.options.shape, state.width, state.height)
        } else {
            None
        };
        // Detach when unwanted, or when the shape changed under a live
        // engine (its clip geometry is fixed at construction).
        let mut detached = false;
        let mut stale = false;
        {
            // Blur is baked into the effect: a blur change rebuilds the
            // engine like a shape change. Custom polygon clips can update
            // their mask in place (used during shape morph animation).
            if let (Some(acrylic::ClipSpec::Custom(pts)), Some(engine)) =
                (&want_spec, state.acrylic.as_mut())
            {
                if matches!(engine.spec(), acrylic::ClipSpec::Custom(_))
                    && (engine.blur_amount() - state.options.backdrop_blur).abs() <= f32::EPSILON
                    && engine.update_clip_points(pts.clone()).is_ok()
                {
                    stale = false;
                } else {
                    stale = true;
                }
            } else {
                stale = match (&want_spec, state.acrylic.as_ref()) {
                    (Some(want), Some(engine)) => {
                        engine.spec() != want
                            || (engine.blur_amount() - state.options.backdrop_blur).abs()
                                > f32::EPSILON
                    }
                    _ => want_spec.is_none(),
                };
            }
        }
        if stale && state.acrylic.is_some() {
            tracing::info!(window_id = state.id.0, want_spec = ?want_spec, "shaped acrylic detaching (unwanted or shape changed)");
            state.acrylic = None;
            state.dcomp = None;
            state.target = None;
            state.hwnd_target = None;
            detached = true;
        }
        if want_spec.is_some() && state.acrylic.is_none() {
            let spec = want_spec.clone().unwrap();
            match acrylic::AcrylicEngine::new(
                state.hwnd,
                spec,
                state.width,
                state.height,
                state.options.backdrop_blur,
                state.options.backdrop_tint,
                state.options.backdrop_opacity,
            ) {
                Ok(engine) => {
                    tracing::info!(window_id = state.id.0, spec = ?engine.spec(), "shaped acrylic attached (Composition backdrop)");
                    state.acrylic = Some(engine);
                    // Content now renders into the acrylic engine's
                    // Composition tree; drop any previous surfaces.
                    state.dcomp = None;
                    state.target = None;
                    state.hwnd_target = None;
                }
                Err(e) => {
                    tracing::warn!(window_id = state.id.0, error = %e, "shaped acrylic unavailable; keeping DWM backdrop");
                    // Deterministic DWM fallback: the engine Drop reset
                    // the accent policy, so re-apply the backdrop kind.
                    if let Some(kind) = state.options.backdrop {
                        if let Err(be) = apply_backdrop(state.hwnd, kind) {
                            tracing::warn!(window_id = state.id.0, error = %be, "DWM backdrop re-apply after failed acrylic attach failed");
                        }
                    }
                }
            }
        } else if want_spec.is_none() && detached {
            if let Some(kind) = state.options.backdrop {
                if let Err(e) = apply_backdrop(state.hwnd, kind) {
                    tracing::warn!(window_id = state.id.0, "backdrop re-apply after acrylic detach failed: {e}");
                }
            }
        } else if want_spec.is_some() {
            if let Some(engine) = &mut state.acrylic {
                // Tint color/opacity are live: apply without rebuild.
                engine.set_tint(state.options.backdrop_tint, state.options.backdrop_opacity);
                if let Err(e) = engine.resize(state.width, state.height) {
                    tracing::warn!(window_id = state.id.0, error = %e, "acrylic resize failed");
                }
            }
        }
    }

    fn apply_shape_state(state: &mut NativeWindow, shape: WindowShape) {
        let hwnd = state.hwnd;
        state.options.shape = shape;
        refresh_acrylic(state);
        // Region always carries the shape (see creation): with acrylic
        // active it clips the Composition presentation to the exact
        // shape; without it, it is the shape.
        let options = state.options.clone();
        apply_shape(hwnd, &options, state.width, state.height, state.acrylic.is_some());
        unsafe {
            // No background erase: WM_ERASEBKGND is suppressed, so D2D
            // overwrites the whole client area without flashing the old bg.
            let _ = InvalidateRect(hwnd, None, false);
        }
    }

    pub fn set_window_shape(id: WindowId, shape: WindowShape) -> CoreResult<()> {
        get_hwnd(id)?;
        WINDOWS.with(|cell| {
            if let Some(state) = cell.borrow_mut().get_mut(&id) {
                state.shape_anim = None;
                apply_shape_state(state, shape);
            }
        });
        Ok(())
    }

    pub fn set_window_shape_with_animation(
        id: WindowId,
        shape: WindowShape,
        duration_ms: u32,
        easing: Easing,
    ) -> CoreResult<()> {
        get_hwnd(id)?;
        if duration_ms == 0 {
            return set_window_shape(id, shape);
        }
        WINDOWS.with(|cell| {
            let mut map = cell.borrow_mut();
            let state = map.get_mut(&id).ok_or_else(|| err("set_window_shape: window not found"))?;
            let from = state.options.shape.clone();
            state.shape_anim = Some(ShapeAnim {
                from,
                to: shape,
                start_ms: ui::now_ms(),
                duration_ms,
                easing,
            });
            Ok::<(), CoreError>(())
        })
    }

    fn step_shape_anim(state: &mut NativeWindow, now_ms: u64) -> bool {
        let Some(anim) = state.shape_anim.clone() else { return false; };
        let t = if anim.duration_ms == 0 {
            1.0
        } else {
            (now_ms.saturating_sub(anim.start_ms) as f32 / anim.duration_ms as f32).clamp(0.0, 1.0)
        };
        if t >= 1.0 {
            state.shape_anim = None;
            apply_shape_state(state, anim.to);
            true
        } else if let Some(interp) = crate::shape::morph_shapes(
            &anim.from,
            &anim.to,
            anim.easing.apply(t),
            state.width,
            state.height,
        ) {
            apply_shape_state(state, interp);
            true
        } else {
            false
        }
    }

    pub fn set_cursor(id: WindowId, style: CursorStyle) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        let cursor = resolve_cursor(&style)?;
        WINDOWS.with(|cell| {
            if let Some(state) = cell.borrow_mut().get_mut(&id) {
                state.cursor = cursor;
            }
        });
        unsafe {
            let _ = InvalidateRect(hwnd, None, false);
        }
        Ok(())
    }

    /// Start a native window move (call on mouseDown). Mouse capture and
    /// movement are handled in `window_proc` so dragging never blocks JS.
    pub fn start_drag(id: WindowId) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        let mut cursor = POINT::default();
        let mut rect = RECT::default();
        unsafe {
            GetCursorPos(&mut cursor).map_err(|e| err(format!("GetCursorPos failed: {e}")))?;
            GetWindowRect(hwnd, &mut rect).map_err(|e| err(format!("GetWindowRect failed: {e}")))?;
            let _ = SetCapture(hwnd);
        }
        WINDOWS.with(|cell| {
            if let Some(state) = cell.borrow_mut().get_mut(&id) {
                state.drag = Some(DragState {
                    start_cursor: (cursor.x, cursor.y),
                    start_pos: (rect.left, rect.top),
                });
            }
        });
        Ok(())
    }

    fn apply_drag(hwnd: HWND) {
        let drag = WINDOWS.with(|cell| {
            cell.borrow()
                .values()
                .find(|s| s.hwnd == hwnd)
                .and_then(|s| s.drag)
        });
        let Some(drag) = drag else { return; };
        let mut cursor = POINT::default();
        if unsafe { GetCursorPos(&mut cursor) }.is_err() {
            return;
        }
        let dx = cursor.x - drag.start_cursor.0;
        let dy = cursor.y - drag.start_cursor.1;
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                drag.start_pos.0 + dx,
                drag.start_pos.1 + dy,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    fn end_drag(hwnd: HWND) {
        WINDOWS.with(|cell| {
            if let Some(state) = cell.borrow_mut().values_mut().find(|s| s.hwnd == hwnd) {
                state.drag = None;
            }
        });
        unsafe {
            let _ = ReleaseCapture();
        }
    }

    fn resolve_cursor(style: &CursorStyle) -> CoreResult<Option<HCURSOR>> {
        let cursor = match style {
            CursorStyle::Default | CursorStyle::Arrow => unsafe { LoadCursorW(None, IDC_ARROW).ok() },
            CursorStyle::Hand => unsafe { LoadCursorW(None, IDC_HAND).ok() },
            CursorStyle::Text => unsafe { LoadCursorW(None, IDC_IBEAM).ok() },
            CursorStyle::Wait => unsafe { LoadCursorW(None, IDC_WAIT).ok() },
            CursorStyle::Crosshair => unsafe { LoadCursorW(None, IDC_CROSS).ok() },
            CursorStyle::NotAllowed => unsafe { LoadCursorW(None, IDC_NO).ok() },
            CursorStyle::SizeNS => unsafe { LoadCursorW(None, IDC_SIZENS).ok() },
            CursorStyle::SizeWE => unsafe { LoadCursorW(None, IDC_SIZEWE).ok() },
            CursorStyle::SizeNESW => unsafe { LoadCursorW(None, IDC_SIZENESW).ok() },
            CursorStyle::SizeNWSE => unsafe { LoadCursorW(None, IDC_SIZENWSE).ok() },
            CursorStyle::SizeAll => unsafe { LoadCursorW(None, IDC_SIZEALL).ok() },
            CursorStyle::Help => unsafe { LoadCursorW(None, IDC_HELP).ok() },
            CursorStyle::Custom(path) => {
                let key = path.clone();
                if let Some(h) = CUSTOM_CURSORS.with(|cell| cell.borrow().get(&key).copied()) {
                    Some(h)
                } else {
                    let wide = to_wide(path);
                    let h = unsafe { LoadCursorFromFileW(PCWSTR(wide.as_ptr())) }.ok();
                    if let Some(h) = h {
                        CUSTOM_CURSORS.with(|cell| cell.borrow_mut().insert(key, h));
                    }
                    h
                }
            }
        };
        Ok(cursor)
    }

    pub fn load_font(path: &std::path::Path, family: &str) -> CoreResult<()> {
        if !path.is_file() {
            return Err(err(format!("loadFont: file not found: {}", path.display())));
        }
        let wide = to_wide(&path.to_string_lossy());
        let added = unsafe { AddFontResourceExW(PCWSTR(wide.as_ptr()), FR_PRIVATE, None) };
        if added == 0 {
            return Err(err(format!("loadFont: AddFontResourceExW failed for {}", path.display())));
        }
        LOADED_FONTS.with(|cell| {
            let mut list = cell.borrow_mut();
            if !list.iter().any(|(p, _)| p == path) {
                list.push((path.to_path_buf(), family.to_string()));
            }
        });
        Ok(())
    }

    pub fn measure_text(
        content: &str,
        size: f32,
        width: f32,
        height: f32,
        opts: &TextOptions,
    ) -> CoreResult<(f32, f32)> {
        let format = text_format(opts, size)?;
        let wide: Vec<u16> = content.encode_utf16().collect();
        unsafe {
            let factory = shared_dwrite()?;
            let layout = factory
                .CreateTextLayout(&wide, &format, width.max(1.0), height.max(1.0))
                .map_err(|e| err(format!("measureText: CreateTextLayout failed: {e}")))?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout
                .GetMetrics(&mut metrics)
                .map_err(|e| err(format!("measureText: GetMetrics failed: {e}")))?;
            Ok((metrics.width, metrics.height))
        }
    }

    fn shared_dwrite() -> CoreResult<IDWriteFactory> {
        thread_local! {
            static SHARED_DWRITE: RefCell<Option<IDWriteFactory>> = const { RefCell::new(None) };
        }
        if let Some(f) = SHARED_DWRITE.with(|cell| cell.borrow().clone()) {
            return Ok(f);
        }
        let factory = unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED) }
            .map_err(|e| err(format!("DWriteCreateFactory failed: {e}")))?;
        SHARED_DWRITE.with(|cell| *cell.borrow_mut() = Some(factory.clone()));
        Ok(factory)
    }

    /// Build a cached DirectWrite format for the given typography options.
    fn text_format(opts: &TextOptions, size: f32) -> CoreResult<IDWriteTextFormat> {
        let weight = DWRITE_FONT_WEIGHT(opts.weight.clamp(100, 950) as i32);
        let style = if opts.italic { DWRITE_FONT_STYLE_ITALIC } else { DWRITE_FONT_STYLE_NORMAL };
        let font = if opts.font.is_empty() { "Segoe UI" } else { &opts.font };
        let locale = if opts.locale.is_empty() { "en-US" } else { &opts.locale };
        let factory = shared_dwrite()?;
        unsafe {
            let font_wide = to_wide(font);
            let locale_wide = to_wide(locale);
            let format = factory
                .CreateTextFormat(
                    PCWSTR(font_wide.as_ptr()),
                    None,
                    weight,
                    style,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size.max(1.0),
                    PCWSTR(locale_wide.as_ptr()),
                )
                .map_err(|e| err(format!("CreateTextFormat failed: {e}")))?;
            let align = match opts.align {
                TextAlign::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                TextAlign::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                TextAlign::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            };
            let valign = match opts.valign {
                TextVAlign::Top => DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                TextVAlign::Center => DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                TextVAlign::Bottom => DWRITE_PARAGRAPH_ALIGNMENT_FAR,
            };
            let wrap = if opts.wrap { DWRITE_WORD_WRAPPING_WRAP } else { DWRITE_WORD_WRAPPING_NO_WRAP };
            format.SetTextAlignment(align).map_err(|e| err(format!("SetTextAlignment failed: {e}")))?;
            format.SetParagraphAlignment(valign).map_err(|e| err(format!("SetParagraphAlignment failed: {e}")))?;
            format.SetWordWrapping(wrap).map_err(|e| err(format!("SetWordWrapping failed: {e}")))?;
            Ok(format)
        }
    }

    // --- Retained native UI tree ---
    pub fn ui_create(id: WindowId, parent: u64, spec: ElementSpec) -> CoreResult<u64> {
        WINDOWS.with(|cell| {
            let mut map = cell.borrow_mut();
            let state = map.get_mut(&id).ok_or_else(|| err("ui_create: window not found"))?;
            Ok(state.ui.create(parent, spec))
        })
    }

    pub fn ui_append(id: WindowId, parent: u64, child: u64) -> CoreResult<()> {
        WINDOWS.with(|cell| {
            let mut map = cell.borrow_mut();
            let state = map.get_mut(&id).ok_or_else(|| err("ui_append: window not found"))?;
            state.ui.append(parent, child)
        })
    }

    pub fn ui_remove(id: WindowId, el: u64) -> CoreResult<()> {
        WINDOWS.with(|cell| {
            let mut map = cell.borrow_mut();
            let state = map.get_mut(&id).ok_or_else(|| err("ui_remove: window not found"))?;
            state.ui.remove(el)
        })
    }

    pub fn ui_set(id: WindowId, el: u64, prop: &str, value: UiValue) -> CoreResult<()> {
        WINDOWS.with(|cell| {
            let mut map = cell.borrow_mut();
            let state = map.get_mut(&id).ok_or_else(|| err("ui_set: window not found"))?;
            state.ui.set(el, prop, value, ui::now_ms())
        })
    }

    pub fn ui_animate(id: WindowId, el: u64, prop: &str, to: UiValue, duration_ms: u32, easing: Easing) -> CoreResult<()> {
        WINDOWS.with(|cell| {
            let mut map = cell.borrow_mut();
            let state = map.get_mut(&id).ok_or_else(|| err("ui_animate: window not found"))?;
            state.ui.animate(el, prop, to, duration_ms, easing, ui::now_ms())
        })
    }

    pub fn ui_step(now_ms: u64) -> bool {
        WINDOWS.with(|cell| {
            let mut active = false;
            for state in cell.borrow_mut().values_mut() {
                active |= state.ui.step(now_ms);
                active |= step_shape_anim(state, now_ms);
            }
            active
        })
    }

    pub fn ui_hover(id: WindowId, x: i32, y: i32) -> CoreResult<Option<u64>> {
        let (found, cursor) = WINDOWS.with(|cell| {
            let mut map = cell.borrow_mut();
            let state = map.get_mut(&id).ok_or_else(|| err("ui_hover: window not found"))?;
            let w = state.width as f32;
            let h = state.height as f32;
            let (found, style) = state.ui.hover(x as f32, y as f32, w, h, ui::now_ms());
            state.cursor = resolve_cursor(&style)?;
            Ok((found, style))
        })?;
        // Ask Windows to re-evaluate WM_SETCURSOR immediately.
        unsafe {
            SetCursor(resolve_cursor(&cursor)?.unwrap_or_default());
        }
        Ok(found)
    }

    /// Updates shaped-acrylic style knobs (any subset). Tint updates
    /// live; a blur change rebuilds the engine via refresh_acrylic.
    /// Ignored entirely unless the acrylic engine is (re)created —
    /// DWM-material windows keep OS-controlled tint/blur.
    pub fn set_backdrop_style(
        id: WindowId,
        tint: Option<Color>,
        opacity: Option<f32>,
        blur: Option<f32>,
    ) -> CoreResult<()> {
        WINDOWS.with(|cell| {
            if let Some(state) = cell.borrow_mut().get_mut(&id) {
                if let Some(c) = tint {
                    state.options.backdrop_tint = c;
                }
                if let Some(o) = opacity {
                    state.options.backdrop_opacity = o.clamp(0.0, 1.0);
                }
                if let Some(b) = blur {
                    state.options.backdrop_blur = b.max(0.0);
                }
                refresh_acrylic(state);
            }
        });
        Ok(())
    }

    pub fn set_backdrop(id: WindowId, backdrop: BackdropKind) -> CoreResult<()> {
        let hwnd = get_hwnd(id)?;
        let acrylic_active = WINDOWS.with(|cell| {
            let mut active = false;
            if let Some(state) = cell.borrow_mut().get_mut(&id) {
                state.options.backdrop = Some(backdrop);
                refresh_acrylic(state);
                active = state.acrylic.is_some();
            }
            active
        });
        if !acrylic_active {
            apply_backdrop(hwnd, backdrop)?;
        }
        unsafe {
            let _ = InvalidateRect(hwnd, None, true);
        }
        Ok(())
    }

    pub fn set_window_transform(id: WindowId, x: f32, y: f32, scale: f32) -> CoreResult<()> {
        let scale = if scale > 0.0 { scale } else { 1.0 };
        let mut applied = false;
        WINDOWS.with(|cell| {
            if let Some(state) = cell.borrow_mut().get_mut(&id) {
                state.options.transform_x = x;
                state.options.transform_y = y;
                state.options.transform_scale = scale;
                if let Some(surface) = state.dcomp.as_deref() {
                    if let (Some(visual), Some(device)) =
                        (surface._visual.as_ref(), surface.device.as_ref())
                    {
                        let matrix = windows::Foundation::Numerics::Matrix3x2 {
                            M11: scale, M12: 0.0, M21: 0.0, M22: scale, M31: x, M32: y,
                        };
                        unsafe {
                            let _ = visual.SetTransform2(&matrix);
                            let _ = device.Commit();
                        }
                        applied = true;
                    }
                }
                if !applied {
                    if let Some(engine) = &state.acrylic {
                        engine.set_content_transform(x, y, scale);
                        applied = true;
                    }
                }
            }
        });
        if applied {
            Ok(())
        } else {
            Err(err("setTransform: no DirectComposition surface on this window (HWND backend)".to_string()))
        }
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
        let (options, hwnd_target, is_dcomp, acrylic_active) = WINDOWS.with(|cell| {
            let mut map = cell.borrow_mut();
            if let Some(state) = map.values_mut().find(|s| s.hwnd == hwnd) {
                state.width = width;
                state.height = height;
                state.options.width = width as i32;
                state.options.height = height as i32;
                let active = state.acrylic.is_some();
                if let Some(engine) = &mut state.acrylic {
                    if let Err(e) = engine.resize(width, height) {
                        tracing::warn!(error = %e, "acrylic resize failed");
                    }
                }
                (
                    Some(state.options.clone()),
                    state.hwnd_target.clone(),
                    state.dcomp.is_some(),
                    active,
                )
            } else {
                (None, None, false, false)
            }
        });
        if let Some(options) = options {
            // Region tracks the new size even with acrylic active.
            apply_shape(hwnd, &options, width, height, acrylic_active);
            if let Some(target) = hwnd_target {
                let _ = unsafe { target.Resize(&D2D_SIZE_U { width, height }) };
            } else if is_dcomp {
                WINDOWS.with(|cell| {
                    if let Some(state) = cell.borrow_mut().values_mut().find(|s| s.hwnd == hwnd) {
                        resize_dcomp(state, width, height);
                    }
                });
            }
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            // WM_GETOBJECT (0x003D): UIA asks for the raw element
            // provider; ours exposes the retained element tree.
            0x003D => uia::handle_get_object(hwnd, wparam, lparam),
            WM_PAINT => {
                paint(hwnd);
                LRESULT(0)
            }
            // Suppress parent-background erase: D2D paints the full client
            // area on each frame, so erasing first only causes flicker.
            WM_ERASEBKGND => LRESULT(1),
            WM_SETCURSOR => {
                let cursor = WINDOWS.with(|cell| {
                    cell.borrow()
                        .values()
                        .find(|s| s.hwnd == hwnd)
                        .and_then(|s| s.cursor)
                });
                if let Some(cursor) = cursor {
                    unsafe {
                        SetCursor(cursor);
                    }
                    LRESULT(1)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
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
                apply_drag(hwnd);
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                if let Some(id) = WINDOWS.with(|cell| {
                    cell.borrow().iter().find(|(_, s)| s.hwnd == hwnd).map(|(id, _)| *id)
                }) {
                    let _ = ui_hover(id, x, y);
                }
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
                if msg == WM_LBUTTONUP {
                    let dragging = WINDOWS.with(|cell| {
                        cell.borrow().values().any(|s| s.hwnd == hwnd && s.drag.is_some())
                    });
                    if dragging {
                        end_drag(hwnd);
                    }
                }
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let button = if msg == WM_LBUTTONUP { 1 } else if msg == WM_RBUTTONUP { 2 } else { 3 };
                dispatch_ui_event(hwnd, UiEventKind::MouseUp, x, y, button, 0, '\0');
                LRESULT(0)
            }
            WM_CAPTURECHANGED | WM_CANCELMODE => {
                WINDOWS.with(|cell| {
                    if let Some(state) = cell.borrow_mut().values_mut().find(|s| s.hwnd == hwnd) {
                        state.drag = None;
                    }
                });
                DefWindowProcW(hwnd, msg, wparam, lparam)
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
            0x001A => {
                // WM_SETTINGCHANGE: a system setting changed. Forward
                // it (Windows light/dark toggle included) and let the
                // default proc do its usual frame refresh.
                dispatch_ui_event(hwnd, UiEventKind::SettingChange, 0, 0, 0, 0, '\0');
                DefWindowProcW(hwnd, msg, wparam, lparam)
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
                    QUIT_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
                    // Runtime mode may leave the loop running: the JS
                    // lifecycle tick decides stay-headless vs quit.
                    if QUIT_ON_LAST_CLOSE.load(std::sync::atomic::Ordering::SeqCst) {
                        PostQuitMessage(0);
                    }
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

    fn ensure_target(state: &mut NativeWindow) -> CoreResult<ID2D1RenderTarget> {
        if let Some(target) = &state.target {
            return Ok(target.clone());
        }
        // Sync state size to the ACTUAL client area. Creation used the
        // requested OUTER size (frame/title bar included) and the
        // creation-time WM_SIZE fires before state registration, so the
        // render target was sized larger than the client area and D2D
        // stretched it on present -- mouse coords (client pixels) then
        // hit-tested against unstretched logical rects, shifting clicks
        // (worst at the bottom: the permission toggles). Any later
        // WM_SIZE (resize/maximize) resized the target to the true
        // client size, which is why maximizing appeared to fix clicks.
        {
            let mut rect = RECT::default();
            if unsafe { GetClientRect(state.hwnd, &mut rect) }.is_ok() {
                let (cw, ch) = (rect.right.max(0) as u32, rect.bottom.max(0) as u32);
                if cw > 0 && ch > 0 && (cw != state.width || ch != state.height) {
                    tracing::info!(old_w = state.width, old_h = state.height, client_w = cw, client_h = ch, "client size synced from GetClientRect");
                    state.width = cw;
                    state.height = ch;
                    state.options.width = cw as i32;
                    state.options.height = ch as i32;
                }
            }
        }
        // Shaped-acrylic windows render content into a composition
        // swapchain sprite inside the acrylic tree: with no redirection
        // bitmap the window shows only what Composition draws, so neither
        // the DComp nor the HWND target can present this window's content.
        if state.acrylic.is_some() && !state.dcomp_failed {
            match try_create_acrylic_content(state) {
                Ok(target) => {
                    state.target = Some(target.clone());
                    return Ok(target);
                }
                Err(e) => {
                    tracing::warn!(window_id = state.id.0, error = %e, "acrylic content surface unavailable; detaching shaped acrylic");
                    state.acrylic = None;
                    // Composition owned the shape/clip; restore the HWND
                    // region + DWM backdrop path for this window.
                    let options = state.options.clone();
                    apply_shape(state.hwnd, &options, state.width, state.height, false);
                    if let Some(kind) = options.backdrop {
                        if let Err(be) = apply_backdrop(state.hwnd, kind) {
                            tracing::warn!(window_id = state.id.0, error = %be, "DWM backdrop restore after acrylic detach failed");
                        }
                    }
                }
            }
        }
        // DirectComposition backend when selected (env set by the host
        // from Settings for runtime children). Any failure falls back
        // to the proven HWND target permanently for this window.
        if dcomp_wanted() && !state.dcomp_failed && state.acrylic.is_none() {
            match try_create_dcomp(state) {
                Ok(target) => {
                    state.target = Some(target.clone());
                    return Ok(target);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "DirectComposition backend unavailable; falling back to HWND rendering");
                    state.dcomp_failed = true;
                    state.dcomp = None;
                }
            }
        }
        unsafe {
            let factory: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                    .map_err(|e| err(format!("D2D1CreateFactory failed: {e}")))?;
            let target_props = D2D1_RENDER_TARGET_PROPERTIES {
                dpiX: 96.0,
                dpiY: 96.0,
                // Premultiplied alpha like the DComp target: the default
                // alpha mode presents opaque (clear alpha ignored, so
                // transparency and backdrop can never show through).
                pixelFormat: windows::Win32::Graphics::Direct2D::Common::D2D1_PIXEL_FORMAT {
                    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: windows::Win32::Graphics::Direct2D::Common::D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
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
            let render_target: ID2D1RenderTarget = target
                .cast()
                .map_err(|e| err(format!("ID2D1HwndRenderTarget cast failed: {e}")))?;
            state.hwnd_target = Some(target);
            state.target = Some(render_target.clone());
            Ok(render_target)
        }
    }

    /// (Re)create the D2D render target on the swap chain's back buffer.
    fn dcomp_render_target(
        swapchain: &IDXGISwapChain1,
        factory: &ID2D1Factory,
    ) -> Result<ID2D1RenderTarget, String> {
        unsafe {
            let buffer: IDXGISurface = swapchain
                .GetBuffer(0)
                .map_err(|e| format!("DXGI GetBuffer failed: {e}"))?;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                pixelFormat: windows::Win32::Graphics::Direct2D::Common::D2D1_PIXEL_FORMAT {
                    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: windows::Win32::Graphics::Direct2D::Common::D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                ..Default::default()
            };
            factory
                .CreateDxgiSurfaceRenderTarget(&buffer, &props)
                .map_err(|e| format!("CreateDxgiSurfaceRenderTarget failed: {e}"))
        }
    }

    /// Build the D3D11 -> DXGI swap chain -> DirectComposition chain
    /// for a window and return its first render target. The window
    /// region/alpha handling stays HWND-level (SetWindowRgn/layered),
    /// DComp only replaces how presented frames reach the screen.
    fn try_create_dcomp(state: &mut NativeWindow) -> Result<ID2D1RenderTarget, String> {
        unsafe {
            use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
            let dxgi_factory: IDXGIFactory2 = CreateDXGIFactory1()
                .map_err(|e| format!("CreateDXGIFactory1 failed: {e}"))?;
            let mut desc = DXGI_SWAP_CHAIN_DESC1::default();
            desc.Width = state.width.max(1);
            desc.Height = state.height.max(1);
            desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
            desc.SampleDesc.Count = 1;
            desc.SampleDesc.Quality = 0;
            desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
            // Trimmed ladder (post-diagnosis): CreateSwapChainForComposition
            // accepts ONLY flip-model effects with DXGI_SCALING_STRETCH
            // (MS Learn), so bitblt effects/scaling-none/1-buffer cells were
            // provably dead. Remaining axes: effect (flip-sequential first,
            // flip-discard fallback), alpha (premultiplied, then
            // unspecified), device (bgra first, then plain). Max 8 attempts,
            // each logged; first success wins.
            let premult = windows::Win32::Graphics::Dxgi::Common::DXGI_ALPHA_MODE_PREMULTIPLIED;
            let unspec = windows::Win32::Graphics::Dxgi::Common::DXGI_ALPHA_MODE_UNSPECIFIED;
            let effects: [(&str, windows::Win32::Graphics::Dxgi::DXGI_SWAP_EFFECT, windows::Win32::Graphics::Dxgi::Common::DXGI_ALPHA_MODE); 4] = [
                ("flip-sequential", DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, premult),
                ("flip-sequential-unspec", DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, unspec),
                ("flip-discard", windows::Win32::Graphics::Dxgi::DXGI_SWAP_EFFECT_FLIP_DISCARD, premult),
                ("flip-discard-unspec", windows::Win32::Graphics::Dxgi::DXGI_SWAP_EFFECT_FLIP_DISCARD, unspec),
            ];
            let scalings: [(&str, windows::Win32::Graphics::Dxgi::DXGI_SCALING); 1] = [
                ("stretch", windows::Win32::Graphics::Dxgi::DXGI_SCALING_STRETCH),
            ];
            let mut chosen: Option<(ID3D11Device, windows::Win32::Graphics::Dxgi::IDXGISwapChain1)> = None;
            let mut used_attempt = String::new();
            let mut used_device = "";
            let mut used_effect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
            let mut used_alpha = premult;
            let mut used_scaling = windows::Win32::Graphics::Dxgi::DXGI_SCALING_STRETCH;
            let mut used_buffers: u32 = 2;
            let mut fail_count = 0u32;
            let mut last_err = String::new();
            // Device variants: (label, driver type, create flags). 0x20 =
            // D3D11_CREATE_DEVICE_BGRA_SUPPORT.
            // BGRA first: CreateDxgiSurfaceRenderTarget on the swap-chain
            // back buffer requires D3D11_CREATE_DEVICE_BGRA_SUPPORT (0x20) on
            // the device — a plain device creates the swap chain fine, then
            // fails RT creation with E_INVALIDARG (observed on HD 520).
            let device_variants: [(&str, windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE, u32); 2] = [
                ("bgra", D3D_DRIVER_TYPE_HARDWARE, 0x20),
                ("plain", D3D_DRIVER_TYPE_HARDWARE, 0),
            ];
            for (dev_name, driver_type, flags) in device_variants {
                if chosen.is_some() {
                    break;
                }
                let mut device_opt: Option<ID3D11Device> = None;
                let mut context_opt: Option<windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext> = None;
                let created = windows::Win32::Graphics::Direct3D11::D3D11CreateDevice(
                    None,
                    driver_type,
                    windows::Win32::Foundation::HMODULE(std::ptr::null_mut()),
                    windows::Win32::Graphics::Direct3D11::D3D11_CREATE_DEVICE_FLAG(flags),
                    Some(&[D3D_FEATURE_LEVEL_11_0]),
                    D3D11_SDK_VERSION,
                    Some(&mut device_opt),
                    None,
                    Some(&mut context_opt),
                );
                let d3d_device = match created {
                    Ok(()) => match device_opt {
                        Some(d) => d,
                        None => {
                            tracing::warn!(device = dev_name, "DComp device variant returned no device");
                            continue;
                        }
                    },
                    Err(e) => {
                        tracing::warn!(device = dev_name, error = %e, "DComp device variant creation failed");
                        continue;
                    }
                };
                let adapter_probe = d3d_device
                    .cast::<windows::Win32::Graphics::Dxgi::IDXGIDevice>()
                    .and_then(|d| d.GetAdapter())
                    .and_then(|a| a.GetDesc())
                    .map(|d| (String::from_utf16_lossy(&d.Description).trim_end_matches('\0').to_string(), d.VendorId, d.DeviceId, d.DedicatedVideoMemory));
                match &adapter_probe {
                    Ok((name, vendor, device, vram)) => tracing::info!(device = dev_name, adapter = %name, vendor_id = *vendor, device_id = *device, dedicated_vram_mb = *vram / 1048576, "DComp device probe"),
                    Err(e) => tracing::warn!(device = dev_name, error = %e, "DComp adapter probe failed"),
                }
                for (eff_name, effect, alpha) in effects {
                    for (sc_name, scaling) in scalings {
                        for buffers in [2u32] {
                            if chosen.is_some() {
                                break;
                            }
                            desc.SwapEffect = effect;
                            desc.AlphaMode = alpha;
                            desc.Scaling = scaling;
                            desc.BufferCount = buffers;
                            let combo = format!("{eff_name}+{sc_name}+b{buffers}");
                            match dxgi_factory.CreateSwapChainForComposition(&d3d_device, &desc, None::<&windows::Win32::Graphics::Dxgi::IDXGIOutput>) {
                                Ok(sc) => {
                                    used_attempt = combo;
                                    used_device = dev_name;
                                    used_effect = effect;
                                    used_alpha = alpha;
                                    used_scaling = scaling;
                                    used_buffers = buffers;
                                    chosen = Some((d3d_device.clone(), sc));
                                }
                                Err(e) => {
                                    fail_count += 1;
                                    last_err = format!("attempt {dev_name}/{combo}: {e} (w={} h={} fmt={} count={} usage={} buffers={} scaling={} effect={} alpha={})", desc.Width, desc.Height, desc.Format.0, desc.SampleDesc.Count, desc.BufferUsage.0, buffers, scaling.0, effect.0, alpha.0);
                                    tracing::warn!(device = dev_name, attempt = %combo, error = %e, effect = effect.0, alpha = alpha.0, scaling = scaling.0, buffers = buffers, "DComp swap chain attempt failed");
                                }
                            }
                        }
                        if chosen.is_some() {
                            break;
                        }
                    }
                    if chosen.is_some() {
                        break;
                    }
                }
            }
            let (d3d_device, swapchain) = chosen.ok_or_else(|| format!("CreateSwapChainForComposition failed on all hardware attempts ({fail_count} failures); last: {last_err}"))?;
            let dxgi_device: windows::Win32::Graphics::Dxgi::IDXGIDevice = d3d_device
                .cast()
                .map_err(|e| format!("ID3D11Device cast to IDXGIDevice failed: {e}"))?;
            let device: IDCompositionDevice = DCompositionCreateDevice(&dxgi_device)
                .map_err(|e| format!("DCompositionCreateDevice failed: {e}"))?;
            let target = device
                .CreateTargetForHwnd(state.hwnd, true)
                .map_err(|e| format!("CreateTargetForHwnd failed: {e}"))?;
            let visual = device
                .CreateVisual()
                .map_err(|e| format!("CreateVisual failed: {e}"))?;
            let content: windows::core::IUnknown = swapchain
                .cast()
                .map_err(|e| format!("swap chain cast to IUnknown failed: {e}"))?;
            visual
                .SetContent(&content)
                .map_err(|e| format!("visual SetContent failed: {e}"))?;
            // Initial visual transform from creation options (identity
            // unless transformX/Y/Scale were given).
            let tscale = if state.options.transform_scale > 0.0 { state.options.transform_scale } else { 1.0 };
            let matrix = windows::Foundation::Numerics::Matrix3x2 {
                M11: tscale, M12: 0.0, M21: 0.0, M22: tscale,
                M31: state.options.transform_x, M32: state.options.transform_y,
            };
            let _ = visual.SetTransform2(&matrix);
            target
                .SetRoot(&visual)
                .map_err(|e| format!("target SetRoot failed: {e}"))?;
            device.Commit().map_err(|e| format!("DComp Commit failed: {e}"))?;
            let d2d_factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                .map_err(|e| format!("D2D1CreateFactory failed: {e}"))?;
            let surface = Box::new(DcompSurface {
                _d3d_device: d3d_device,
                _dxgi_factory: dxgi_factory,
                device: Some(device),
                _target: Some(target),
                _visual: Some(visual),
                swapchain,
                d2d_factory,
            });
            let render_target = dcomp_render_target(&surface.swapchain, &surface.d2d_factory)?;
            tracing::info!(hwnd = state.hwnd.0 as isize, attempt = %used_attempt, device = used_device, effect = used_effect.0, alpha = used_alpha.0, scaling = used_scaling.0, buffers = used_buffers, failures_before = fail_count, "DirectComposition render target created");
            state.dcomp = Some(surface);
            Ok(render_target)
        }
    }

    /// Content surface for a shaped-acrylic window: a composition
    /// swapchain (same creation constraints as the DComp ladder:
    /// flip-model + stretch, BGRA device for the D2D back-buffer target)
    /// whose visual lives in the acrylic engine's Composition tree,
    /// above the backdrop layers. Stored in `state.dcomp` so paint /
    /// resize / Present reuse the DComp machinery unchanged.
    fn try_create_acrylic_content(
        state: &mut NativeWindow,
    ) -> Result<ID2D1RenderTarget, String> {
        unsafe {
            use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
            let dxgi_factory: IDXGIFactory2 = CreateDXGIFactory1()
                .map_err(|e| format!("CreateDXGIFactory1 failed: {e}"))?;
            let mut device_opt: Option<ID3D11Device> = None;
            let mut context_opt: Option<windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext> =
                None;
            windows::Win32::Graphics::Direct3D11::D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE(std::ptr::null_mut()),
                windows::Win32::Graphics::Direct3D11::D3D11_CREATE_DEVICE_FLAG(0x20),
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                None,
                Some(&mut context_opt),
            )
            .map_err(|e| format!("D3D11CreateDevice (bgra) failed: {e}"))?;
            let d3d_device = device_opt
                .ok_or_else(|| "D3D11CreateDevice (bgra) returned no device".to_string())?;
            let premult = windows::Win32::Graphics::Dxgi::Common::DXGI_ALPHA_MODE_PREMULTIPLIED;
            let mut desc = DXGI_SWAP_CHAIN_DESC1::default();
            desc.Width = state.width.max(1);
            desc.Height = state.height.max(1);
            desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
            desc.SampleDesc.Count = 1;
            desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
            desc.Scaling = windows::Win32::Graphics::Dxgi::DXGI_SCALING_STRETCH;
            desc.AlphaMode = premult;
            desc.BufferCount = 2;
            let mut chosen: Option<IDXGISwapChain1> = None;
            let mut chosen_effect = 0i32;
            let mut last_err = String::new();
            for effect in [
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                windows::Win32::Graphics::Dxgi::DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ] {
                desc.SwapEffect = effect;
                match dxgi_factory.CreateSwapChainForComposition(
                    &d3d_device,
                    &desc,
                    None::<&windows::Win32::Graphics::Dxgi::IDXGIOutput>,
                ) {
                    Ok(sc) => {
                        chosen = Some(sc);
                        chosen_effect = effect.0;
                        break;
                    }
                    Err(e) => {
                        last_err = format!("effect={}: {e}", effect.0);
                        tracing::warn!(error = %e, effect = effect.0, "acrylic content swap chain attempt failed");
                    }
                }
            }
            let swapchain = chosen
                .ok_or_else(|| format!("acrylic content swap chain failed on all attempts; last: {last_err}"))?;
            let content: windows::core::IUnknown = swapchain
                .cast()
                .map_err(|e| format!("acrylic swap chain cast to IUnknown failed: {e}"))?;
            let (w, h) = (state.width, state.height);
            match state.acrylic.as_mut() {
                Some(engine) => engine.set_content_surface(&content, w, h)?,
                None => return Err("acrylic content requested without an engine".to_string()),
            }
            let d2d_factory: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                    .map_err(|e| format!("D2D1CreateFactory failed: {e}"))?;
            let surface = Box::new(DcompSurface {
                _d3d_device: d3d_device,
                _dxgi_factory: dxgi_factory,
                device: None,
                _target: None,
                _visual: None,
                swapchain,
                d2d_factory,
            });
            let render_target = dcomp_render_target(&surface.swapchain, &surface.d2d_factory)?;
            tracing::info!(window_id = state.id.0, effect = chosen_effect, width = w, height = h, "acrylic content surface created (Composition swapchain)");
            if let Some(engine) = &state.acrylic {
                let tscale = if state.options.transform_scale > 0.0 {
                    state.options.transform_scale
                } else {
                    1.0
                };
                engine.set_content_transform(
                    state.options.transform_x,
                    state.options.transform_y,
                    tscale,
                );
            }
            state.dcomp = Some(surface);
            Ok(render_target)
        }
    }

    /// Resize the DComp swap chain and rebuild its render target
    /// (DXGI-surface targets cannot be Resized in place).
    fn resize_dcomp(state: &mut NativeWindow, width: u32, height: u32) {
        let Some(surface) = state.dcomp.as_deref() else {
            return;
        };
        // Clone the COM pointers so no borrow of `state` survives the
        // mutations below (dropping the target releases the back buffer).
        let swapchain = surface.swapchain.clone();
        let factory = surface.d2d_factory.clone();
        state.target = None;
        state.images.clear();
        let result = unsafe {
            swapchain
                .ResizeBuffers(
                    0,
                    width.max(1),
                    height.max(1),
                    windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                    windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(0),
                )
                .map_err(|e| format!("ResizeBuffers failed: {e}"))
                .and_then(|()| dcomp_render_target(&swapchain, &factory))
        };
        match result {
            Ok(target) => state.target = Some(target),
            Err(e) => {
                tracing::warn!(error = %e, "DComp resize failed; disabling DComp for this window");
                if let Some(engine) = &mut state.acrylic {
                    engine.clear_content();
                } else {
                    state.dcomp_failed = true;
                }
                state.dcomp = None;
            }
        }
    }

    /// Force a synchronous repaint of every window (invalidate + UpdateWindow)
    /// so the presented frame deterministically reflects all queued commands,
    /// instead of depending on when the message loop next dispatches WM_PAINT.
    pub(crate) fn repaint_all() {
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
        target: &ID2D1RenderTarget,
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
        let started = std::time::Instant::now();
        let result = render_inner(hwnd);
        record_frame(started.elapsed());
        result
    }

    fn render_inner(hwnd: HWND) -> CoreResult<()> {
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
                        DrawCommand::Text { content, x, y, width, height, size, color, opts } => {
                            match draw_text(&mut state.text_formats, &target, content, *x, *y, *width, *height, *size, *color, opts) {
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
                if !state.ui.is_empty() {
                    state.ui.render(
                        &mut state.text_formats,
                        &mut state.images,
                        &target,
                        target_size.width as f32,
                        target_size.height as f32,
                    );
                }
                if let Err(e) = target.EndDraw(None, None) {
                    // Standard D2D recovery: drop the target so the next
                    // paint recreates it (device-lost / stale target cases).
                    tracing::error!(error = %e, "EndDraw failed; dropping render target for recreation");
                    state.target = None;
                    if state.dcomp.is_some() {
                        if let Some(engine) = &mut state.acrylic {
                            // Acrylic content surface died; forget the
                            // sprite so the next paint recreates it fresh.
                            engine.clear_content();
                        } else {
                            // A failed DComp frame means the device is gone;
                            // disable DComp for this window (HWND fallback).
                            state.dcomp_failed = true;
                        }
                        state.dcomp = None;
                    }
                } else if let Some(surface) = state.dcomp.as_deref() {
                    // HWND targets present inside EndDraw; DComp needs the
                    // explicit swap-chain Present to show the frame.
                    let hr = surface.swapchain.Present(1, DXGI_PRESENT(0));
                    if hr.0 < 0 {
                        tracing::warn!(hr = hr.0, "DComp Present failed");
                    }
                }
            }
            Ok(())
        })
    }

    fn draw_text(
        formats: &mut HashMap<(String, u32, u16, bool, String, u8), IDWriteTextFormat>,
        target: &ID2D1RenderTarget,
        content: &str,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        size: f32,
        color: Color,
        opts: &TextOptions,
    ) -> CoreResult<()> {
        let key = (
            opts.font.clone(),
            (size * 10.0) as u32,
            opts.weight,
            opts.italic,
            opts.locale.clone(),
            opts.align as u8 | ((opts.valign as u8) << 2) | ((opts.wrap as u8) << 4),
        );
        if !formats.contains_key(&key) {
            let format = text_format(opts, size)?;
            formats.insert(key.clone(), format);
        }
        let format = formats.get(&key).unwrap();
        let factory = shared_dwrite()?;
        unsafe {
            let w = width.max(1.0);
            let h = height.max(1.0);
            let display: String = if opts.ellipsis && !opts.wrap {
                ellipsize(&factory, format, content, w, h)
            } else {
                content.to_string()
            };
            let wide: Vec<u16> = display.encode_utf16().collect();
            let layout = factory
                .CreateTextLayout(&wide, format, w, h)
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

    fn ellipsize(factory: &IDWriteFactory, format: &IDWriteTextFormat, text: &str, width: f32, height: f32) -> String {
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let layout = factory.CreateTextLayout(&wide, format, width, height);
            let Ok(layout) = layout else { return text.to_string() };
            let mut metrics = DWRITE_TEXT_METRICS::default();
            if layout.GetMetrics(&mut metrics).is_err() || metrics.width <= width {
                return text.to_string();
            }
        }
        let chars: Vec<char> = text.chars().collect();
        let mut lo = 0usize;
        let mut hi = chars.len();
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            let candidate: String = chars[..mid].iter().collect::<String>() + "…";
            let cw: Vec<u16> = candidate.encode_utf16().collect();
            let fits = unsafe {
                factory.CreateTextLayout(&cw, format, width, height)
                    .and_then(|l| {
                        let mut m = DWRITE_TEXT_METRICS::default();
                        l.GetMetrics(&mut m)?;
                        Ok(m.width <= width)
                    })
                    .unwrap_or(false)
            };
            if fits { lo = mid; } else { hi = mid - 1; }
        }
        chars[..lo].iter().collect::<String>() + "…"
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

    #[test]
    fn elements_from_commands_roots_text_and_images_only() {
        let commands = vec![
            DrawCommand::Clear(Color::BLACK),
            DrawCommand::FillRectangle { x: 0.0, y: 0.0, width: 10.0, height: 10.0, color: Color::BLACK },
            DrawCommand::Text {
                content: "hello".to_string(),
                x: 5.0,
                y: 6.0,
                width: 100.0,
                height: 20.0,
                size: 14.0,
                color: Color::WHITE,
                opts: Default::default(),
            },
            DrawCommand::Image {
                path: std::path::PathBuf::from("assets/cat.png"),
                x: 1.0,
                y: 2.0,
                width: 30.0,
                height: 40.0,
                opacity: 1.0,
            },
        ];
        let elements = elements_from_commands(&commands, "My Window");
        assert_eq!(elements.len(), 3);
        assert_eq!(elements[0].kind, UiElementKind::Window);
        assert_eq!(elements[0].name, "My Window");
        assert_eq!(elements[0].kind.control_type_id(), 50032);
        assert_eq!(elements[1].kind, UiElementKind::Text);
        assert_eq!(elements[1].name, "hello");
        assert_eq!(elements[1].kind.control_type_id(), 50020);
        assert_eq!(elements[2].kind, UiElementKind::Image);
        assert_eq!(elements[2].name, "cat.png");
        assert_eq!(elements[2].kind.control_type_id(), 50021);
    }

    #[test]
    fn elements_empty_commands_still_have_root() {
        let elements = elements_from_commands(&[], "Solo");
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0].name, "Solo");
    }
}

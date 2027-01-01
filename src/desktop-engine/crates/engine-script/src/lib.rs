//! Build 2 JavaScript bridge: QuickJS (`rquickjs`) + the public `Engine.*`
//! API, bound to the proven Build 1 native layer in `engine-win`.
//!
//! Entry points (`run_dropped`):
//! - a single `.js` file (quick tests; relative assets resolve next to it)
//! - an experience folder (`experience.json` + `main.js` + assets;
//!   relative assets resolve inside the folder)
//!
//! API style is `await`-first (`await Engine.createWindow({...})`). In this
//! single-process build the calls return values synchronously and `await`
//! resolves immediately; Build 3's process split turns them into real
//! promises without breaking scripts. Top-level `await` is supported.
//!
//! Timers (`setTimeout`/`setInterval`) and input events are serviced from
//! the Win32 message loop: `engine-win` calls the tick/event handlers
//! registered here, which dispatch into the live JS context on the UI thread.
//!
//! rquickjs 0.15 notes (verified against the crate sources): `Object::new`
//! and `Function::new(ctx, closure)` both return `Result`; there is no
//! `From<closure> for Function`; `Rest`/`Opt` live in `rquickjs::function`;
//! optional trailing JS arguments must be `Opt<T>` params or omitting them
//! raises a MissingArgs error at runtime.

use engine_core::{CoreError, CoreResult};
use engine_win::{
    BackdropKind, Color, DrawCommand, UiEvent, UiEventKind, WindowId, WindowOptions, WindowShape,
    WindowStateInfo, WindowStyle,
};
use rquickjs::function::{Opt, Rest};
use rquickjs::{Ctx, Error, FromJs, Function, IntoJs, Object, Runtime, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const SCRIPT_API_VERSION: &str = "build2";

fn err(message: String) -> CoreError {
    CoreError::Message(message)
}

/// Per-experience state captured by the JS closures.
/// Events from a socket's receiver thread to poll().
enum WsEvent {
    Msg(bool, Vec<u8>),
    Close,
    OverLimit,
}

struct ScriptState {
    name: String,
    base_dir: PathBuf,
    storage_path: PathBuf,
    grants_path: PathBuf,
    /// Most recently created window (used as notify balloon owner).
    last_window: std::sync::Mutex<Option<WindowId>>,
    /// Pending file-watch notifications ("added:name" etc.), drained on tick.
    file_events: Arc<std::sync::Mutex<Vec<String>>>,
    /// Raw watcher directory handles (usize), closed when replaced.
    watch_handles: Arc<std::sync::Mutex<Vec<usize>>>,
    /// Sequential hotkey id source for registerHotKey.
    hotkey_seq: std::sync::Mutex<i32>,
    /// Open WebSocket handles by id: (session, connect, socket) as
    /// raw WinHTTP handles (usize), closed on close()/replacement.
    sockets: Arc<std::sync::Mutex<HashMap<u64, (usize, usize, usize)>>>,
    socket_seq: std::sync::Mutex<u64>,
    /// Per-socket receiver-thread channels. The thread owns the blocking
    /// fragment-loop receives (a partial message stays in the thread);
    /// poll() just recv_timeout()s on the channel.
    ws_receivers: Arc<std::sync::Mutex<HashMap<u64, std::sync::Arc<std::sync::mpsc::Receiver<WsEvent>>>>>,
    /// Resolved entry script path (for the setAlive scan).
    entry_path: PathBuf,
}

/// The live JS runtime. Replaced wholesale on every new drop/run: the old
/// context (and its timers/handlers) is dropped with it.
struct ScriptRuntime {
    _runtime: Runtime,
    context: rquickjs::Context,
    state: Arc<ScriptState>,
}

thread_local! {
    static CURRENT: RefCell<Option<ScriptRuntime>> = const { RefCell::new(None) };
    /// True while an outer call holds rquickjs's internal runtime borrow via
    /// `Context::with`. A native API that pumps Win32 messages (ShellExecuteW,
    /// file dialogs, etc.) can re-enter the message loop on this thread; event
    /// and tick dispatch must not re-borrow the same `RefCell` runtime.
    static IN_JS_CALL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Lifecycle (headless) state, crate-level so the host heartbeat thread
/// can read the outcome without touching the JS context. Set by the
/// setAlive binding + the tick decision on the message-loop thread.
static ALIVE_DECLARED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static STAY_DECIDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static STAY_ALIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// (decision made, stay headless) for the host heartbeat backstop.
pub fn lifecycle_outcome() -> (bool, bool) {
    (
        STAY_DECIDED.load(std::sync::atomic::Ordering::SeqCst),
        STAY_ALIVE.load(std::sync::atomic::Ordering::SeqCst),
    )
}

pub fn stay_alive() -> bool {
    STAY_ALIVE.load(std::sync::atomic::Ordering::SeqCst)
}

pub mod ix;
pub use ix::{lock_up_write, push_ix_incoming, set_ix_up_handle};
use ix::ix_write_line;

const TIMERS_AND_EVENTS_JS: &str = r#"
globalThis.__fluidosTimers = new Map();
globalThis.__fluidosTimerSeq = 1;
globalThis.__fluidosEventHandlers = [];
globalThis.setTimeout = function (fn, ms, ...args) {
  const id = globalThis.__fluidosTimerSeq++;
  globalThis.__fluidosTimers.set(id, { fn, args, due: Date.now() + Math.max(0, Number(ms) || 0), interval: 0 });
  return id;
};
globalThis.setInterval = function (fn, ms, ...args) {
  const every = Math.max(1, Number(ms) || 1);
  const id = globalThis.__fluidosTimerSeq++;
  globalThis.__fluidosTimers.set(id, { fn, args, due: Date.now() + every, interval: every });
  return id;
};
globalThis.clearTimeout = function (id) { globalThis.__fluidosTimers.delete(id); };
globalThis.clearInterval = function (id) { globalThis.__fluidosTimers.delete(id); };
globalThis.__fluidosTick = function () {
  const now = Date.now();
  for (const [id, t] of Array.from(globalThis.__fluidosTimers)) {
    if (!globalThis.__fluidosTimers.has(id)) continue;
    if (t.due <= now) {
      if (t.interval > 0) { t.due = now + t.interval; }
      else { globalThis.__fluidosTimers.delete(id); }
      try {
        const r = t.fn(...t.args);
        if (r && r.catch) r.catch((e) => console.error(e));
      } catch (e) { console.error(e); }
    }
  }
};
globalThis.__fluidosRegisterEvent = function (kind, windowId, fn) {
  globalThis.__fluidosEventHandlers.push({ kind, windowId, fn });
};
globalThis.__fluidosRaf = new Map();
globalThis.__fluidosRafSeq = 1;
globalThis.requestAnimationFrame = function (fn) {
  const id = globalThis.__fluidosRafSeq++;
  globalThis.__fluidosRaf.set(id, fn);
  return id;
};
globalThis.cancelAnimationFrame = function (id) { globalThis.__fluidosRaf.delete(id); };
globalThis.__fluidosRafTick = function (ts) {
  const batch = Array.from(globalThis.__fluidosRaf.entries());
  globalThis.__fluidosRaf.clear();
  for (const [id, fn] of batch) {
    try { fn(ts); } catch (e) { console.error(e); }
  }
};
globalThis.__fluidosDispatchEvent = function (ev) {
  for (const h of globalThis.__fluidosEventHandlers) {
    if (h.kind != null && h.kind !== ev.type) continue;
    if (h.windowId != null && h.windowId !== ev.windowId) continue;
    try {
      const r = h.fn(ev);
      if (r && r.catch) r.catch((e) => console.error(e));
    } catch (e) { console.error(e); }
  }
};
globalThis.__fluidosWatchCallbacks = [];
globalThis.__fluidosRegisterWatch = function (fn) {
  globalThis.__fluidosWatchCallbacks.push(fn);
};
globalThis.__fluidosNotifyFileChanged = function (info) {
  for (const cb of globalThis.__fluidosWatchCallbacks) {
    try {
      const r = cb(info);
      if (r && r.catch) r.catch((e) => console.error(e));
    } catch (e) { console.error(e); }
  }
};
globalThis.__fluidosLastWindowClosedCb = null;
Engine.onLastWindowClosed = function (fn) {
  globalThis.__fluidosLastWindowClosedCb = fn;
};
globalThis.__fluidosShouldStayAlive = function (declared, granted) {
  if (!declared || !granted) return false;
  const cb = globalThis.__fluidosLastWindowClosedCb;
  if (!cb) return false;
  try { return cb() === true; } catch (e) { console.error(e); return false; }
};
"#;

fn js_err(ctx: &Ctx, message: &str) -> Error {
    match message.into_js(ctx) {
        Ok(value) => ctx.throw(value),
        Err(e) => e,
    }
}

fn value_to_string<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> String {
    if let Some(s) = value.as_string() {
        if let Ok(text) = s.to_string_lossy() {
            return text;
        }
    }
    if let Some(i) = value.as_int() {
        return i.to_string();
    }
    if let Some(f) = value.as_float() {
        return f.to_string();
    }
    if let Some(b) = value.as_bool() {
        return b.to_string();
    }
    if value.is_null() {
        return "null".to_string();
    }
    if value.is_undefined() {
        return "undefined".to_string();
    }
    if let Ok(Some(text)) = ctx.json_stringify(value.clone()) {
        if let Ok(s) = text.to_string_lossy() {
            return s;
        }
    }
    value.type_name().to_string()
}

fn parse_color(text: &str) -> Result<Color, String> {
    let hex = text.trim().trim_start_matches('#');
    let value = u32::from_str_radix(hex, 16)
        .map_err(|_| format!("invalid color '{text}' (want #RRGGBB)"))?;
    match hex.len() {
        6 => Ok(Color::new(
            ((value >> 16) & 0xFF) as u8,
            ((value >> 8) & 0xFF) as u8,
            (value & 0xFF) as u8,
            255,
        )),
        8 => Ok(Color::new(
            ((value >> 16) & 0xFF) as u8,
            ((value >> 8) & 0xFF) as u8,
            (value & 0xFF) as u8,
            ((value >> 24) & 0xFF) as u8,
        )),
        _ => Err(format!("invalid color '{text}' (want #RRGGBB)")),
    }
}

fn parse_text_options(ctx: &Ctx<'_>, obj: Option<&Object<'_>>) -> Result<engine_win::TextOptions, Error> {
    let mut opts = engine_win::TextOptions::default();
    let Some(obj) = obj else { return Ok(opts) };
    if let Some(font) = get_opt::<String>(obj, "font").map_err(|m| js_err(ctx, &m))? {
        opts.font = font;
    }
    if let Some(weight) = get_opt::<u16>(obj, "weight").map_err(|m| js_err(ctx, &m))? {
        opts.weight = weight;
    }
    if let Some(italic) = get_opt::<bool>(obj, "italic").map_err(|m| js_err(ctx, &m))? {
        opts.italic = italic;
    }
    if let Some(locale) = get_opt::<String>(obj, "locale").map_err(|m| js_err(ctx, &m))? {
        opts.locale = locale;
    }
    if let Some(align) = get_opt::<String>(obj, "align").map_err(|m| js_err(ctx, &m))? {
        opts.align = match align.as_str() {
            "center" | "centre" => engine_win::TextAlign::Center,
            "right" | "end" => engine_win::TextAlign::Right,
            _ => engine_win::TextAlign::Left,
        };
    }
    if let Some(valign) = get_opt::<String>(obj, "valign").map_err(|m| js_err(ctx, &m))? {
        opts.valign = match valign.as_str() {
            "center" | "middle" => engine_win::TextVAlign::Center,
            "bottom" => engine_win::TextVAlign::Bottom,
            _ => engine_win::TextVAlign::Top,
        };
    }
    if let Some(wrap) = get_opt::<bool>(obj, "wrap").map_err(|m| js_err(ctx, &m))? {
        opts.wrap = wrap;
    }
    if let Some(ellipsis) = get_opt::<bool>(obj, "ellipsis").map_err(|m| js_err(ctx, &m))? {
        opts.ellipsis = ellipsis;
    }
    Ok(opts)
}

fn opts_width(opts: &engine_win::TextOptions) -> f32 {
    if opts.wrap { 800.0 } else { 4000.0 }
}

fn parse_ui_value<'js>(ctx: &Ctx<'js>, prop: &str, value: Value<'js>) -> Result<engine_win::UiValue, Error> {
    use engine_win::{CursorStyle, Easing, LayoutAlign, LayoutDirection, LayoutJustify, UiValue};
    if let Some(b) = value.as_bool() {
        return Ok(UiValue::Bool(b));
    }
    let num = js_number(&value);
    if let Some(n) = num {
        return Ok(UiValue::Num(n));
    }
    let text = value_to_string(ctx, &value);
    match prop {
        "fill" | "hoverFill" => {
            let c = parse_color(&text).map_err(|m| js_err(ctx, &m))?;
            Ok(UiValue::Color(c))
        }
        "cursor" | "hoverCursor" => Ok(UiValue::Cursor(CursorStyle::from_name(&text))),
        "easing" => Ok(UiValue::Easing(match text.as_str() {
            "linear" => Easing::Linear,
            "easeInOut" | "ease-in-out" => Easing::EaseInOut,
            _ => Easing::EaseOut,
        })),
        "layout" => Ok(UiValue::LayoutDirection(match text.as_str() {
            "row" | "horizontal" => LayoutDirection::Row,
            "column" | "vertical" => LayoutDirection::Column,
            _ => LayoutDirection::None,
        })),
        "layoutAlign" => Ok(UiValue::LayoutAlign(match text.as_str() {
            "center" => LayoutAlign::Center,
            "end" => LayoutAlign::End,
            "stretch" => LayoutAlign::Stretch,
            _ => LayoutAlign::Start,
        })),
        "layoutJustify" => Ok(UiValue::LayoutJustify(match text.as_str() {
            "center" => LayoutJustify::Center,
            "end" => LayoutJustify::End,
            "spaceBetween" | "space-between" => LayoutJustify::SpaceBetween,
            _ => LayoutJustify::Start,
        })),
        _ => Ok(UiValue::Text(text)),
    }
}

fn parse_element_spec(ctx: &Ctx<'_>, obj: &Object<'_>) -> Result<engine_win::ElementSpec, Error> {
    use engine_win::{CursorStyle, Easing, ElementKind, LayoutDirection};
    let mut spec = engine_win::ElementSpec::default();
    spec.kind = match get_opt::<String>(obj, "type").map_err(|m| js_err(ctx, &m))?.as_deref() {
        Some("rect") => ElementKind::Rect,
        Some("rounded") | Some("roundedRect") => ElementKind::RoundedRect,
        Some("ellipse") => ElementKind::Ellipse,
        Some("text") => ElementKind::Text,
        Some("image") => ElementKind::Image,
        _ => ElementKind::Container,
    };
    let num = |key: &str| -> Result<Option<f32>, Error> {
        let v = obj.get::<_, Option<Value>>(key).map_err(|e| js_err(ctx, &format!("{e}")))?;
        Ok(v.and_then(|v| js_number(&v)))
    };
    let boolean = |key: &str| -> Result<Option<bool>, Error> {
        get_opt::<bool>(obj, key).map_err(|m| js_err(ctx, &m))
    };
    let text = |key: &str| -> Result<Option<String>, Error> {
        get_opt::<String>(obj, key).map_err(|m| js_err(ctx, &m))
    };
    if let Some(v) = num("x")? { spec.x = v; }
    if let Some(v) = num("y")? { spec.y = v; }
    if let Some(v) = num("width")? { spec.width = v; }
    if let Some(v) = num("height")? { spec.height = v; }
    if let Some(v) = num("radius")? { spec.radius = v; }
    if let Some(v) = num("opacity")? { spec.opacity = v.clamp(0.0, 1.0); }
    if let Some(v) = num("textSize")? { spec.text_size = v.max(1.0); }
    if let Some(v) = num("imageOpacity")? { spec.image_opacity = v.clamp(0.0, 1.0); }
    if let Some(v) = num("transitionMs")? { spec.transition_ms = v.max(0.0) as u32; }
    if let Some(v) = num("gap")? { spec.layout.gap = v; }
    if let Some(v) = text("fill")? { spec.fill = Some(parse_color(&v).map_err(|m| js_err(ctx, &m))?); }
    if let Some(v) = text("hoverFill")? { spec.hover_fill = Some(parse_color(&v).map_err(|m| js_err(ctx, &m))?); }
    if let Some(v) = text("text")? { spec.text = v; }
    if let Some(v) = text("font")? { spec.text_opts.font = v; }
    if let Some(v) = text("locale")? { spec.text_opts.locale = v; }
    if let Some(v) = text("align")? {
        spec.text_opts.align = match v.as_str() {
            "center" | "centre" => engine_win::TextAlign::Center,
            "right" | "end" => engine_win::TextAlign::Right,
            _ => engine_win::TextAlign::Left,
        };
    }
    if let Some(v) = text("valign")? {
        spec.text_opts.valign = match v.as_str() {
            "center" | "middle" => engine_win::TextVAlign::Center,
            "bottom" => engine_win::TextVAlign::Bottom,
            _ => engine_win::TextVAlign::Top,
        };
    }
    if let Some(v) = text("cursor")? { spec.cursor = CursorStyle::from_name(&v); }
    if let Some(v) = text("hoverCursor")? { spec.hover_cursor = Some(CursorStyle::from_name(&v)); }
    if let Some(v) = text("easing")? {
        spec.easing = match v.as_str() {
            "linear" => Easing::Linear,
            "easeInOut" | "ease-in-out" => Easing::EaseInOut,
            _ => Easing::EaseOut,
        };
    }
    if let Some(v) = text("layout")? {
        spec.layout.direction = match v.as_str() {
            "row" | "horizontal" => LayoutDirection::Row,
            "column" | "vertical" => LayoutDirection::Column,
            _ => LayoutDirection::None,
        };
    }
    if let Some(v) = text("layoutAlign")? {
        spec.layout.align = match v.as_str() {
            "center" => engine_win::LayoutAlign::Center,
            "end" => engine_win::LayoutAlign::End,
            "stretch" => engine_win::LayoutAlign::Stretch,
            _ => engine_win::LayoutAlign::Start,
        };
    }
    if let Some(v) = text("layoutJustify")? {
        spec.layout.justify = match v.as_str() {
            "center" => engine_win::LayoutJustify::Center,
            "end" => engine_win::LayoutJustify::End,
            "spaceBetween" | "space-between" => engine_win::LayoutJustify::SpaceBetween,
            _ => engine_win::LayoutJustify::Start,
        };
    }
    if let Some(v) = text("padding")? {
        let nums: Vec<f32> = v.split(',').filter_map(|s| s.trim().parse().ok()).collect();
        spec.layout.padding = match nums.len() {
            1 => [nums[0]; 4],
            2 => [nums[0], nums[1], nums[0], nums[1]],
            3 => [nums[0], nums[1], nums[2], nums[1]],
            4 => [nums[0], nums[1], nums[2], nums[3]],
            _ => return Err(js_err(ctx, "padding expects 1-4 numbers")),
        };
    }
    if let Some(v) = num("weight")? { spec.text_opts.weight = v.clamp(100.0, 950.0) as u16; }
    if let Some(v) = boolean("italic")? { spec.text_opts.italic = v; }
    if let Some(v) = boolean("wrap")? { spec.text_opts.wrap = v; }
    if let Some(v) = boolean("ellipsis")? { spec.text_opts.ellipsis = v; }
    if let Some(v) = boolean("clip")? { spec.clip = v; spec.layout.clip = v; }
    if let Some(v) = boolean("visible")? { spec.visible = v; }
    if let Some(v) = text("image")? { spec.image = Some(std::path::PathBuf::from(v)); }
    Ok(spec)
}

fn make_element_handle<'js>(
    ctx: Ctx<'js>,
    window: WindowId,
    el_id: u64,
) -> Result<Object<'js>, Error> {
    let obj = Object::new(ctx.clone())?;
    obj.set("id", el_id)?;
    obj.set(
        "set",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, prop: String, value: Value<'js>| -> Result<(), Error> {
            let v = parse_ui_value(&ctx, &prop, value)?;
            engine_win::ui_set(window, el_id, &prop, v)
                .map_err(|e| js_err(&ctx, &format!("element.set failed: {e}")))
        })?,
    )?;
    let a_ctx = ctx.clone();
    obj.set(
        "animate",
        Function::new(a_ctx, move |ctx: Ctx<'js>, prop: String, to: Value<'js>, duration_ms: f64, easing: Opt<String>| -> Result<(), Error> {
            use engine_win::Easing;
            let v = parse_ui_value(&ctx, &prop, to)?;
            let e = match easing.0.as_deref() {
                Some("linear") => Easing::Linear,
                Some("easeInOut") | Some("ease-in-out") => Easing::EaseInOut,
                _ => Easing::EaseOut,
            };
            engine_win::ui_animate(window, el_id, &prop, v, duration_ms.max(0.0) as u32, e)
                .map_err(|err| js_err(&ctx, &format!("element.animate failed: {err}")))
        })?,
    )?;
    obj.set(
        "append",
        Function::new(ctx.clone(), move |ctx: Ctx<'_>, child: Value<'_>| -> Result<(), Error> {
            let child_id = match child.as_object() {
                Some(o) => o.get::<_, Option<u64>>("id").ok().flatten(),
                None => child.as_int().map(|i| i as u64),
            }.ok_or_else(|| js_err(&ctx, "element.append: expected a child element"))?;
            engine_win::ui_append(window, el_id, child_id)
                .map_err(|e| js_err(&ctx, &format!("element.append failed: {e}")))
        })?,
    )?;
    obj.set(
        "remove",
        Function::new(ctx.clone(), move |ctx: Ctx<'_>| -> Result<(), Error> {
            engine_win::ui_remove(window, el_id)
                .map_err(|e| js_err(&ctx, &format!("element.remove failed: {e}")))
        })?,
    )?;
    Ok(obj)
}

fn value_window_id(value: &Value) -> Result<WindowId, String> {
    if let Some(i) = value.as_int() {
        return Ok(WindowId(i as u64));
    }
    if let Some(obj) = value.as_object() {
        if let Ok(Some(i)) = obj.get::<_, Option<i64>>("id") {
            return Ok(WindowId(i as u64));
        }
    }
    Err("expected a window handle or numeric id".to_string())
}

fn resolve_asset(state: &ScriptState, path: &str) -> PathBuf {
    let candidate = PathBuf::from(path);
    if candidate.is_absolute() {
        candidate
    } else {
        state.base_dir.join(candidate)
    }
}

fn get_opt<'js, T: FromJs<'js>>(opts: &Object<'js>, key: &str) -> Result<Option<T>, String> {
    opts.get(key).map_err(|e| e.to_string())
}

fn js_number(v: &Value) -> Option<f32> {
    v.as_float()
        .map(|f| f as f32)
        .or_else(|| v.as_int().map(|i| i as f32))
}

/// `points: [[x, y], ...]` — normalized 0..=1 fractions of window size.
fn shape_points_from_value(v: &Value) -> Result<Vec<(f32, f32)>, String> {
    let arr = v
        .as_array()
        .ok_or_else(|| "points must be an array of [x, y] pairs".to_string())?;
    let mut points = Vec::new();
    for i in 0..arr.len() {
        let pair: Value = arr.get(i).map_err(|e| e.to_string())?;
        let pair_arr = pair
            .as_array()
            .ok_or_else(|| "each point must be a [x, y] pair".to_string())?;
        if pair_arr.len() < 2 {
            return Err("each point must be a [x, y] pair".to_string());
        }
        let x: Value = pair_arr.get(0).map_err(|e| e.to_string())?;
        let y: Value = pair_arr.get(1).map_err(|e| e.to_string())?;
        match (js_number(&x), js_number(&y)) {
            (Some(x), Some(y)) => points.push((x, y)),
            _ => return Err("point coordinates must be numbers".to_string()),
        }
    }
    Ok(points)
}

fn shape_viewbox(opts: &Object) -> Result<Option<(f32, f32)>, String> {
    match get_opt::<rquickjs::Array>(opts, "viewBox")? {
        None => Ok(None),
        Some(arr) => {
            if arr.len() < 2 {
                return Err("viewBox must be [width, height]".to_string());
            }
            let w: Value = arr.get(0).map_err(|e| e.to_string())?;
            let h: Value = arr.get(1).map_err(|e| e.to_string())?;
            match (js_number(&w), js_number(&h)) {
                (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Ok(Some((w, h))),
                _ => Err("viewBox must be [width, height] with positive numbers".to_string()),
            }
        }
    }
}

fn svg_read_number(path: &str, bytes: &[u8], i: &mut usize) -> Result<f32, String> {
    while *i < bytes.len() && (bytes[*i] == b',' || bytes[*i].is_ascii_whitespace()) {
        *i += 1;
    }
    let start = *i;
    if *i < bytes.len() && (bytes[*i] == b'-' || bytes[*i] == b'+') {
        *i += 1;
    }
    let mut seen_digit = false;
    while *i < bytes.len() {
        let b = bytes[*i];
        if b.is_ascii_digit() {
            seen_digit = true;
            *i += 1;
        } else if b == b'.' {
            *i += 1;
        } else if (b == b'e' || b == b'E') && seen_digit {
            *i += 1;
            if *i < bytes.len() && (bytes[*i] == b'-' || bytes[*i] == b'+') {
                *i += 1;
            }
        } else {
            break;
        }
    }
    if !seen_digit {
        return Err(format!("expected number at position {start} in SVG path"));
    }
    path[start..*i]
        .parse::<f32>()
        .map_err(|_| format!("bad number in SVG path at position {start}"))
}

fn flatten_cubic(
    out: &mut Vec<(f32, f32)>,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
) {
    const STEPS: usize = 24;
    for s in 1..=STEPS {
        let t = s as f32 / STEPS as f32;
        let u = 1.0 - t;
        out.push((
            u * u * u * p0.0 + 3.0 * u * u * t * p1.0 + 3.0 * u * t * t * p2.0 + t * t * t * p3.0,
            u * u * u * p0.1 + 3.0 * u * u * t * p1.1 + 3.0 * u * t * t * p2.1 + t * t * t * p3.1,
        ));
    }
}

fn flatten_quad(out: &mut Vec<(f32, f32)>, p0: (f32, f32), p1: (f32, f32), p2: (f32, f32)) {
    const STEPS: usize = 16;
    for s in 1..=STEPS {
        let t = s as f32 / STEPS as f32;
        let u = 1.0 - t;
        out.push((
            u * u * p0.0 + 2.0 * u * t * p1.0 + t * t * p2.0,
            u * u * p0.1 + 2.0 * u * t * p1.1 + t * t * p2.1,
        ));
    }
}

/// Minimal SVG path-data parser: M/m L/l H/h V/v C/c Q/q S/s Z/z.
/// Curves are flattened to polyline segments (24 steps per cubic, 16
/// per quadratic); arcs (A/a) are rejected. Points come back
/// normalized — divided by `viewBox` when given, else fitted to their
/// bounding box.
fn parse_svg_path_points(
    path: &str,
    view_box: Option<(f32, f32)>,
) -> Result<Vec<(f32, f32)>, String> {
    let bytes = path.as_bytes();
    let mut raw: Vec<(f32, f32)> = Vec::new();
    let (mut cx, mut cy) = (0f32, 0f32);
    let (mut sx, mut sy) = (0f32, 0f32);
    let mut prev_cubic_ctrl: Option<(f32, f32)> = None;
    let mut cmd: u8 = 0;
    let mut moveto_pending = false;
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let b = bytes[i];
        if b.is_ascii_alphabetic() {
            i += 1;
            match b {
                b'M' | b'm' => {
                    cmd = b;
                    moveto_pending = true;
                }
                b'L' | b'l' | b'H' | b'h' | b'V' | b'v' | b'C' | b'c' | b'Q' | b'q' | b'S'
                | b's' => {
                    cmd = b;
                    moveto_pending = false;
                }
                b'Z' | b'z' => {
                    raw.push((sx, sy));
                    cx = sx;
                    cy = sy;
                    cmd = 0;
                    continue;
                }
                other => {
                    return Err(format!(
                        "unsupported SVG path command '{}' (supported: M L H V C Q S Z)",
                        other as char
                    ))
                }
            }
            continue;
        }
        if cmd == 0 {
            return Err("SVG path data must start with a command (M...)".to_string());
        }
        let eff = if moveto_pending {
            cmd
        } else {
            match cmd {
                b'M' => b'L',
                b'm' => b'l',
                other => other,
            }
        };
        match eff {
            b'M' | b'm' | b'L' | b'l' => {
                let x = svg_read_number(path, bytes, &mut i)?;
                let y = svg_read_number(path, bytes, &mut i)?;
                let (x, y) = if eff == b'm' || eff == b'l' {
                    (cx + x, cy + y)
                } else {
                    (x, y)
                };
                if eff == b'M' || eff == b'm' {
                    sx = x;
                    sy = y;
                    moveto_pending = false;
                }
                cx = x;
                cy = y;
                prev_cubic_ctrl = None;
                raw.push((x, y));
            }
            b'H' | b'h' => {
                let x = svg_read_number(path, bytes, &mut i)?;
                cx = if eff == b'h' { cx + x } else { x };
                prev_cubic_ctrl = None;
                raw.push((cx, cy));
            }
            b'V' | b'v' => {
                let y = svg_read_number(path, bytes, &mut i)?;
                cy = if eff == b'v' { cy + y } else { y };
                prev_cubic_ctrl = None;
                raw.push((cx, cy));
            }
            b'C' | b'c' => {
                let rel = eff == b'c';
                let mut n = [0f32; 6];
                for v in n.iter_mut() {
                    *v = svg_read_number(path, bytes, &mut i)?;
                }
                let adj = |v: f32, base: f32| if rel { base + v } else { v };
                let p1 = (adj(n[0], cx), adj(n[1], cy));
                let p2 = (adj(n[2], cx), adj(n[3], cy));
                let p3 = (adj(n[4], cx), adj(n[5], cy));
                flatten_cubic(&mut raw, (cx, cy), p1, p2, p3);
                prev_cubic_ctrl = Some(p2);
                cx = p3.0;
                cy = p3.1;
            }
            b'S' | b's' => {
                let rel = eff == b's';
                let mut n = [0f32; 4];
                for v in n.iter_mut() {
                    *v = svg_read_number(path, bytes, &mut i)?;
                }
                let adj = |v: f32, base: f32| if rel { base + v } else { v };
                let p1 = match prev_cubic_ctrl {
                    Some((px, py)) => (2.0 * cx - px, 2.0 * cy - py),
                    None => (cx, cy),
                };
                let p2 = (adj(n[0], cx), adj(n[1], cy));
                let p3 = (adj(n[2], cx), adj(n[3], cy));
                flatten_cubic(&mut raw, (cx, cy), p1, p2, p3);
                prev_cubic_ctrl = Some(p2);
                cx = p3.0;
                cy = p3.1;
            }
            b'Q' | b'q' => {
                let rel = eff == b'q';
                let mut n = [0f32; 4];
                for v in n.iter_mut() {
                    *v = svg_read_number(path, bytes, &mut i)?;
                }
                let adj = |v: f32, base: f32| if rel { base + v } else { v };
                let p1 = (adj(n[0], cx), adj(n[1], cy));
                let p2 = (adj(n[2], cx), adj(n[3], cy));
                flatten_quad(&mut raw, (cx, cy), p1, p2);
                prev_cubic_ctrl = None;
                cx = p2.0;
                cy = p2.1;
            }
            _ => return Err("internal SVG path parser state error".to_string()),
        }
    }
    if raw.is_empty() {
        return Err("SVG path produced no points".to_string());
    }
    Ok(match view_box {
        Some((w, h)) => raw.into_iter().map(|(x, y)| (x / w, y / h)).collect(),
        None => {
            let (mut min_x, mut min_y) = (f32::INFINITY, f32::INFINITY);
            let (mut max_x, mut max_y) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
            for &(x, y) in &raw {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
            let span_x = max_x - min_x;
            let span_y = max_y - min_y;
            raw.into_iter()
                .map(|(x, y)| {
                    (
                        if span_x > 0.0 { (x - min_x) / span_x } else { 0.0 },
                        if span_y > 0.0 { (y - min_y) / span_y } else { 0.0 },
                    )
                })
                .collect()
        }
    })
}

/// Build a WindowShape from a shape name plus an optional JS options
/// object ({radius}, {points}, {path, viewBox}). Used by createWindow
/// options and by w.setShape().
fn shape_from_js(shape: &str, opts: Option<&Object>) -> Result<WindowShape, String> {
    let (name, inline_radius) = match shape.split_once(':') {
        Some((name, rest)) => (name.to_string(), rest.parse::<f32>().ok()),
        None => (shape.to_string(), None),
    };
    let radius_opt = match opts {
        Some(o) => get_opt::<f32>(o, "radius")?,
        None => None,
    };
    match name.to_ascii_lowercase().as_str() {
        "rect" | "rectangle" => Ok(WindowShape::Rectangle),
        "ellipse" => Ok(WindowShape::Ellipse),
        "rounded" => Ok(WindowShape::Rounded {
            radius: inline_radius.or(radius_opt).unwrap_or(18.0),
        }),
        "corners" => {
            let base = inline_radius.or(radius_opt).unwrap_or(18.0);
            let get_r = |o: &Object, names: &[&str]| -> Option<f32> {
                names.iter().find_map(|n| get_opt::<f32>(o, n).ok().flatten())
            };
            let (top_left, top_right, bottom_right, bottom_left) = match opts {
                Some(o) => (
                    get_r(o, &["topLeft", "tl"]).unwrap_or(base),
                    get_r(o, &["topRight", "tr"]).unwrap_or(base),
                    get_r(o, &["bottomRight", "br"]).unwrap_or(base),
                    get_r(o, &["bottomLeft", "bl"]).unwrap_or(base),
                ),
                None => (base, base, base, base),
            };
            Ok(WindowShape::Corners {
                top_left, top_right, bottom_right, bottom_left,
            })
        }
        "custom" => {
            let o = opts.ok_or_else(|| {
                "shape 'custom' requires options with points: [[x,y],...] (0..=1 fractions)"
                    .to_string()
            })?;
            let pts = get_opt::<Value>(o, "points")?.ok_or_else(|| {
                "shape 'custom' requires points: [[x,y],...] (0..=1 fractions)".to_string()
            })?;
            Ok(WindowShape::Custom(shape_points_from_value(&pts)?))
        }
        "svg" => {
            let o = opts
                .ok_or_else(|| "shape 'svg' requires options with path: \"M...\"".to_string())?;
            let path = get_opt::<String>(o, "path")?
                .ok_or_else(|| "shape 'svg' requires path: \"M...\"".to_string())?;
            Ok(WindowShape::Custom(parse_svg_path_points(
                &path,
                shape_viewbox(o)?,
            )?))
        }
        other => Err(format!(
            "unknown window shape '{other}' (rect|rounded|ellipse|corners|custom|svg)"
        )),
    }
}

fn backdrop_kind_from_str(s: &str) -> Result<BackdropKind, String> {
    match s.to_ascii_lowercase().as_str() {
        "auto" => Ok(BackdropKind::Auto),
        "none" => Ok(BackdropKind::None),
        "mica" | "mainwindow" => Ok(BackdropKind::MainWindow),
        "acrylic" | "transient" => Ok(BackdropKind::TransientWindow),
        "tabbed" => Ok(BackdropKind::TabbedWindow),
        other => Err(format!(
            "unknown backdrop '{other}' (auto|none|mica|acrylic|tabbed)"
        )),
    }
}

fn parse_options(opts: &Object) -> Result<WindowOptions, String> {
    let mut options = WindowOptions::default();
    let mut had_x = false;
    let mut had_y = false;
    if let Some(title) = get_opt::<String>(opts, "title")? {
        if !title.is_empty() {
            options.title = title;
        }
    }
    if let Some(x) = get_opt::<i32>(opts, "x")? {
        options.x = x;
        had_x = true;
    }
    if let Some(y) = get_opt::<i32>(opts, "y")? {
        options.y = y;
        had_y = true;
    }
    if let Some(width) = get_opt::<i32>(opts, "width")? {
        options.width = width;
    }
    if let Some(height) = get_opt::<i32>(opts, "height")? {
        options.height = height;
    }
    if let Some(style) = get_opt::<String>(opts, "style")? {
        options.style = match style.to_ascii_lowercase().as_str() {
            "borderless" => WindowStyle::Borderless,
            "titled" => WindowStyle::Titled,
            other => return Err(format!("unknown window style '{other}' (titled|borderless)")),
        };
    }
    if let Some(shape) = get_opt::<String>(opts, "shape")? {
        options.shape = shape_from_js(&shape, Some(opts))?;
    }
    if let Some(alpha) = get_opt::<i32>(opts, "alpha")? {
        options.alpha = alpha.clamp(0, 255) as u8;
    }
    if let Some(on_top) = get_opt::<bool>(opts, "alwaysOnTop")? {
        options.always_on_top = on_top;
    }
    if let Some(click) = get_opt::<bool>(opts, "clickThrough")? {
        options.click_through = click;
    }
    if let Some(visible) = get_opt::<bool>(opts, "visible")? {
        options.visible = visible;
    }
    if let Some(backdrop) = get_opt::<String>(opts, "backdrop")? {
        options.backdrop = Some(backdrop_kind_from_str(&backdrop)?);
    }
    // Shaped-acrylic style knobs (composition path only; DWM materials
    // ignore them): tint hex color, tint opacity 0..1, blur radius px.
    if let Some(tint) = get_opt::<String>(opts, "backdropTint")? {
        options.backdrop_tint = parse_color(&tint)?;
    }
    if let Some(o) = get_opt::<f32>(opts, "backdropOpacity")? {
        options.backdrop_opacity = o.clamp(0.0, 1.0);
    }
    if let Some(b) = get_opt::<f32>(opts, "backdropBlur")? {
        options.backdrop_blur = b.max(0.0);
    }
    if let Some(tx) = get_opt::<f32>(opts, "transformX")? {
        options.transform_x = tx;
    }
    if let Some(ty) = get_opt::<f32>(opts, "transformY")? {
        options.transform_y = ty;
    }
    if let Some(ts) = get_opt::<f32>(opts, "transformScale")? {
        options.transform_scale = ts;
    }
    // Monitor placement: `monitor` is an index into
    // Engine.system.displays() order, or "primary". Given x/y are
    // relative to that monitor's origin; omitted axes are centered.
    if let Some(monitor_value) = get_opt::<Value>(opts, "monitor")? {
        #[cfg(windows)]
        {
            let list = displays_info()?;
            let idx: i64 = if let Some(i) = monitor_value.as_int() {
                i as i64
            } else if let Some(s) = monitor_value
                .as_string()
                .and_then(|s| s.to_string_lossy().ok())
            {
                if s.eq_ignore_ascii_case("primary") {
                    list.iter()
                        .position(|d| d.primary)
                        .map(|p| p as i64)
                        .unwrap_or(0)
                } else {
                    return Err("monitor must be an index or \"primary\"".to_string());
                }
            } else {
                return Err("monitor must be an index or \"primary\"".to_string());
            };
            if idx < 0 || idx as usize >= list.len() {
                return Err(format!(
                    "monitor index {idx} out of range ({} attached)",
                    list.len()
                ));
            }
            let d = &list[idx as usize];
            options.x = if had_x {
                d.x + options.x
            } else {
                d.x + ((d.width - options.width) / 2).max(0)
            };
            options.y = if had_y {
                d.y + options.y
            } else {
                d.y + ((d.height - options.height) / 2).max(0)
            };
        }
        #[cfg(not(windows))]
        {
            let _ = &monitor_value;
        }
    }
    // Anchored popup placement: `anchor` is a rect {x,y,width,height}
    // (e.g. another window's getState()), `placement` one of
    // below|above|left|right (default below) plus optional
    // offsetX/offsetY gaps. Wins over x/y/monitor when present.
    if let Some(anchor) = get_opt::<Object>(opts, "anchor")? {
        let ax = get_opt::<i32>(&anchor, "x")?.unwrap_or(0);
        let ay = get_opt::<i32>(&anchor, "y")?.unwrap_or(0);
        let aw = get_opt::<i32>(&anchor, "width")?.unwrap_or(0);
        let ah = get_opt::<i32>(&anchor, "height")?.unwrap_or(0);
        let off_x = get_opt::<i32>(opts, "offsetX")?.unwrap_or(0);
        let off_y = get_opt::<i32>(opts, "offsetY")?.unwrap_or(0);
        let placement = get_opt::<String>(opts, "placement")?.unwrap_or_else(|| "below".to_string());
        match placement.to_ascii_lowercase().as_str() {
            "below" => {
                options.x = ax + off_x;
                options.y = ay + ah + off_y;
            }
            "above" => {
                options.x = ax + off_x;
                options.y = ay - options.height + off_y;
            }
            "right" => {
                options.x = ax + aw + off_x;
                options.y = ay + off_y;
            }
            "left" => {
                options.x = ax - options.width + off_x;
                options.y = ay + off_y;
            }
            other => {
                return Err(format!(
                    "unknown placement '{other}' (below|above|left|right)"
                ))
            }
        }
    }
    Ok(options)
}

fn register_event<'js>(
    ctx: &Ctx<'js>,
    kind: Option<&str>,
    window_id: Option<u64>,
    func: Function<'js>,
) -> Result<(), Error> {
    let register: Function<'js> = ctx.globals().get("__fluidosRegisterEvent")?;
    // Send JS null (not undefined) for wildcard kind/windowId: Option<T>
    // converts to undefined, which the JS dispatcher's null checks miss.
    let kind_value = match kind {
        Some(k) => k.to_string().into_js(ctx)?,
        None => Value::new_null(ctx.clone()),
    };
    let window_value = match window_id {
        Some(id) => id.into_js(ctx)?,
        None => Value::new_null(ctx.clone()),
    };
    let _ = register.call::<_, Value>((kind_value, window_value, func))?;
    Ok(())
}

fn make_state_object<'js>(
    ctx: Ctx<'js>,
    info: &WindowStateInfo,
) -> Result<Object<'js>, Error> {
    let obj = Object::new(ctx)?;
    obj.set("id", info.id.0)?;
    obj.set("x", info.x)?;
    obj.set("y", info.y)?;
    obj.set("width", info.width)?;
    obj.set("height", info.height)?;
    obj.set("alpha", info.alpha)?;
    obj.set("clickThrough", info.click_through)?;
    obj.set("alwaysOnTop", info.always_on_top)?;
    Ok(obj)
}

fn queue(
    ctx: &Ctx,
    id: WindowId,
    command: DrawCommand,
    what: &str,
) -> Result<(), Error> {
    engine_win::queue_command(id, command)
        .map_err(|e| js_err(ctx, &format!("{what} failed: {e}")))
}

fn add_event_method<'js>(
    ctx: &Ctx<'js>,
    obj: &Object<'js>,
    name: &'static str,
    kind: &'static str,
    id: WindowId,
) -> Result<(), Error> {
    obj.set(
        name,
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, func: Function<'js>| {
            register_event(&ctx, Some(kind), Some(id.0), func)
        })?,
    )
}

fn make_window_handle<'js>(
    ctx: Ctx<'js>,
    id: WindowId,
    state: &Arc<ScriptState>,
) -> Result<Object<'js>, Error> {
    let obj = Object::new(ctx.clone())?;
    obj.set("id", id.0)?;

    obj.set(
        "clear",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>, color: String| -> Result<(), Error> {
                let parsed = parse_color(&color).map_err(|m| js_err(&ctx, &m))?;
                queue(&ctx, id, DrawCommand::Clear(parsed), "clear")
            },
        )?,
    )?;
    obj.set(
        "fillRect",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>, x: f32, y: f32, w: f32, h: f32, color: String| -> Result<(), Error> {
                let parsed = parse_color(&color).map_err(|m| js_err(&ctx, &m))?;
                queue(
                    &ctx,
                    id,
                    DrawCommand::FillRectangle { x, y, width: w, height: h, color: parsed },
                    "fillRect",
                )
            },
        )?,
    )?;
    obj.set(
        "fillRoundedRect",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>,
                  x: f32,
                  y: f32,
                  w: f32,
                  h: f32,
                  radius: f32,
                  color: String|
                  -> Result<(), Error> {
                let parsed = parse_color(&color).map_err(|m| js_err(&ctx, &m))?;
                queue(
                    &ctx,
                    id,
                    DrawCommand::FillRoundedRectangle {
                        x,
                        y,
                        width: w,
                        height: h,
                        radius,
                        color: parsed,
                    },
                    "fillRoundedRect",
                )
            },
        )?,
    )?;
    obj.set(
        "fillEllipse",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>, cx: f32, cy: f32, rx: f32, ry: f32, color: String| -> Result<(), Error> {
                let parsed = parse_color(&color).map_err(|m| js_err(&ctx, &m))?;
                queue(
                    &ctx,
                    id,
                    DrawCommand::FillEllipse { cx, cy, radius_x: rx, radius_y: ry, color: parsed },
                    "fillEllipse",
                )
            },
        )?,
    )?;
    obj.set(
        "text",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  content: String,
                  x: f32,
                  y: f32,
                  size: f32,
                  color: String,
                  extra: Opt<Value<'js>>|
                  -> Result<(), Error> {
                let parsed = parse_color(&color).map_err(|m| js_err(&ctx, &m))?;
                let mut opts = engine_win::TextOptions::default();
                let mut max_width = None;
                // 6th arg may be a legacy maxWidth number or an options object
                // (which can also carry maxWidth); merged into one parameter so
                // the closure stays within rquickjs' 8-argument IntoJsFunc limit.
                if let Some(extra) = extra.0 {
                    if let Some(obj) = extra.as_object() {
                        opts = parse_text_options(&ctx, Some(obj))?;
                        max_width = get_opt::<f32>(obj, "maxWidth")
                            .map_err(|m| js_err(&ctx, &m))?;
                    } else if let Some(n) = extra.as_number() {
                        max_width = Some(n as f32);
                    }
                }
                queue(
                    &ctx,
                    id,
                    DrawCommand::Text {
                        content,
                        x,
                        y,
                        width: max_width.unwrap_or_else(|| opts_width(&opts)),
                        height: size * 1.9,
                        size,
                        color: parsed,
                        opts,
                    },
                    "text",
                )
            },
        )?,
    )?;
    obj.set(
        "setCursor",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>, style: String| -> Result<(), Error> {
                engine_win::set_cursor(id, engine_win::CursorStyle::from_name(&style))
                    .map_err(|e| js_err(&ctx, &format!("setCursor failed: {e}")))
            },
        )?,
    )?;
    obj.set(
        "measureText",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, content: String, size: f32, opts: Opt<Object<'js>>| -> Result<Value<'js>, Error> {
                let opts = parse_text_options(&ctx, opts.0.as_ref())?;
                let (w, h) = engine_win::measure_text(&content, size, opts_width(&opts), size * 1.9, &opts)
                    .map_err(|e| js_err(&ctx, &format!("measureText failed: {e}")))?;
                let obj = Object::new(ctx.clone())?;
                obj.set("width", w)?;
                obj.set("height", h)?;
                obj.into_js(&ctx)
            },
        )?,
    )?;
    let font_state = state.clone();
    obj.set(
        "loadFont",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>, path: String, family: Opt<String>| -> Result<bool, Error> {
                let resolved = scoped_path(&font_state, &path)
                    .map_err(|m| js_err(&ctx, &m))?;
                engine_win::load_font(&resolved, family.0.as_deref().unwrap_or(""))
                    .map_err(|e| js_err(&ctx, &format!("loadFont failed: {e}")))?;
                Ok(true)
            },
        )?,
    )?;
    obj.set(
        "createElement",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, opts: Object<'js>| -> Result<Object<'js>, Error> {
                let parent = get_opt::<u64>(&opts, "parent")
                    .map_err(|m| js_err(&ctx, &m))?
                    .unwrap_or(1);
                let spec = parse_element_spec(&ctx, &opts)?;
                let el_id = engine_win::ui_create(id, parent, spec)
                    .map_err(|e| js_err(&ctx, &format!("createElement failed: {e}")))?;
                make_element_handle(ctx, id, el_id)
            },
        )?,
    )?;
    obj.set(
        "set",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, prop: String, value: Value<'js>| -> Result<(), Error> {
                let v = parse_ui_value(&ctx, &prop, value)?;
                engine_win::ui_set(id, 1, &prop, v)
                    .map_err(|e| js_err(&ctx, &format!("set failed: {e}")))
            },
        )?,
    )?;
    let image_state = state.clone();
    obj.set(
        "image",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>,
                  path: String,
                  x: f32,
                  y: f32,
                  w: f32,
                  h: f32,
                  opacity: Opt<f32>|
                  -> Result<(), Error> {
                let resolved = resolve_asset(&image_state, &path);
                queue(
                    &ctx,
                    id,
                    DrawCommand::Image {
                        path: resolved,
                        x,
                        y,
                        width: w,
                        height: h,
                        opacity: opacity.0.unwrap_or(1.0),
                    },
                    "image",
                )
            },
        )?,
    )?;
    obj.set(
        "setAlpha",
        Function::new(ctx.clone(), move |ctx: Ctx<'_>, alpha: i32| -> Result<(), Error> {
            engine_win::set_alpha(id, alpha.clamp(0, 255) as u8)
                .map_err(|e| js_err(&ctx, &format!("setAlpha failed: {e}")))
        })?,
    )?;
    obj.set(
        "setClickThrough",
        Function::new(ctx.clone(), move |ctx: Ctx<'_>, on: bool| -> Result<(), Error> {
            engine_win::set_click_through(id, on)
                .map_err(|e| js_err(&ctx, &format!("setClickThrough failed: {e}")))
        })?,
    )?;
    obj.set(
        "setAlwaysOnTop",
        Function::new(ctx.clone(), move |ctx: Ctx<'_>, on: bool| -> Result<(), Error> {
            engine_win::set_always_on_top(id, on)
                .map_err(|e| js_err(&ctx, &format!("setAlwaysOnTop failed: {e}")))
        })?,
    )?;
    obj.set(
        "setPosition",
        Function::new(ctx.clone(), move |ctx: Ctx<'_>, x: i32, y: i32| -> Result<(), Error> {
            engine_win::set_position(id, x, y)
                .map_err(|e| js_err(&ctx, &format!("setPosition failed: {e}")))
        })?,
    )?;
    obj.set(
        "setSize",
        Function::new(ctx.clone(), move |ctx: Ctx<'_>, w: i32, h: i32| -> Result<(), Error> {
            engine_win::set_size(id, w, h)
                .map_err(|e| js_err(&ctx, &format!("setSize failed: {e}")))
        })?,
    )?;
    obj.set(
        "startDrag",
        Function::new(ctx.clone(), move |ctx: Ctx<'_>| -> Result<(), Error> {
            engine_win::start_drag(id)
                .map_err(|e| js_err(&ctx, &format!("startDrag failed: {e}")))
        })?,
    )?;
    obj.set(
        "setShape",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, shape: String, rest: Rest<Value<'js>>| -> Result<(), Error> {
                let args: Vec<Value<'js>> = rest.iter().cloned().collect();
                let first_is_num = args.first().map(|v| v.as_number().is_some()).unwrap_or(false);
                let (opts_obj, dur_idx) = if first_is_num {
                    (None, 0)
                } else {
                    (args.first().and_then(|v| v.as_object()), 1)
                };
                let built = shape_from_js(&shape, opts_obj)
                    .map_err(|m| js_err(&ctx, &m))?;
                let duration_ms = args.get(dur_idx)
                    .and_then(|v| v.as_number())
                    .unwrap_or(0.0)
                    .max(0.0) as u32;
                let easing = match args.get(dur_idx + 1)
                    .and_then(|v| v.as_string())
                    .and_then(|s| s.to_string_lossy().ok())
                    .as_deref()
                {
                    Some("linear") => engine_win::Easing::Linear,
                    Some("easeInOut") | Some("ease-in-out") => engine_win::Easing::EaseInOut,
                    _ => engine_win::Easing::EaseOut,
                };
                if duration_ms == 0 {
                    engine_win::set_window_shape(id, built)
                        .map_err(|e| js_err(&ctx, &format!("setShape failed: {e}")))
                } else {
                    engine_win::set_window_shape_with_animation(id, built, duration_ms, easing)
                        .map_err(|e| js_err(&ctx, &format!("setShape failed: {e}")))
                }
            },
        )?,
    )?;
    obj.set(
        "setVisible",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>, visible: bool| -> Result<(), Error> {
                engine_win::set_visible(id, visible)
                    .map_err(|e| js_err(&ctx, &format!("setVisible failed: {e}")))
            },
        )?,
    )?;
    obj.set(
        "show",
        Function::new(ctx.clone(), move |ctx: Ctx<'_>| -> Result<(), Error> {
            engine_win::set_visible(id, true)
                .map_err(|e| js_err(&ctx, &format!("show failed: {e}")))
        })?,
    )?;
    obj.set(
        "setBackdrop",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>, kind: String, opts: Option<Object>| -> Result<(), Error> {
                let backdrop = backdrop_kind_from_str(&kind).map_err(|m| js_err(&ctx, &m))?;
                engine_win::set_backdrop(id, backdrop)
                    .map_err(|e| js_err(&ctx, &format!("setBackdrop failed: {e}")))?;
                // Optional style object: {tint:"#RRGGBB", opacity:0..1,
                // blur:px}. Tint updates live; blur rebuilds the engine.
                if let Some(opts) = &opts {
                    let tint = match get_opt::<String>(opts, "tint") {
                        Ok(Some(s)) => Some(
                            parse_color(&s).map_err(|m| js_err(&ctx, &m))?,
                        ),
                        Ok(None) => None,
                        Err(m) => return Err(js_err(&ctx, &m)),
                    };
                    let opacity = get_opt::<f32>(opts, "opacity")
                        .map_err(|m| js_err(&ctx, &m))?;
                    let blur = get_opt::<f32>(opts, "blur").map_err(|m| js_err(&ctx, &m))?;
                    engine_win::set_backdrop_style(id, tint, opacity, blur)
                        .map_err(|e| js_err(&ctx, &format!("setBackdrop style failed: {e}")))?;
                }
                Ok(())
            },
        )?,
    )?;
    obj.set(
        "setTransform",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>, x: f32, y: f32, scale: f32| -> Result<(), Error> {
                engine_win::set_window_transform(id, x, y, scale)
                    .map_err(|e| js_err(&ctx, &format!("setTransform failed: {e}")))
            },
        )?,
    )?;
    obj.set(
        "hide",
        Function::new(ctx.clone(), move |ctx: Ctx<'_>| -> Result<(), Error> {
            engine_win::set_visible(id, false)
                .map_err(|e| js_err(&ctx, &format!("hide failed: {e}")))
        })?,
    )?;
    obj.set(
        "close",
        Function::new(ctx.clone(), move |ctx: Ctx<'_>| -> Result<(), Error> {
            engine_win::close_window(id)
                .map_err(|e| js_err(&ctx, &format!("close failed: {e}")))
        })?,
    )?;
    obj.set(
        "getState",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>, Error> {
            match engine_win::window_state(id) {
                Some(info) => make_state_object(ctx.clone(), &info)?.into_js(&ctx),
                None => Ok(Value::new_null(ctx)),
            }
        })?,
    )?;

    // Per-window event registration helpers.
    add_event_method(&ctx, &obj, "onMouseDown", "mouseDown", id)?;
    add_event_method(&ctx, &obj, "onMouseUp", "mouseUp", id)?;
    add_event_method(&ctx, &obj, "onMouseMove", "mouseMove", id)?;
    add_event_method(&ctx, &obj, "onMouseDoubleClick", "mouseDoubleClick", id)?;
    add_event_method(&ctx, &obj, "onKeyDown", "keyDown", id)?;
    add_event_method(&ctx, &obj, "onKeyUp", "keyUp", id)?;
    obj.set(
        "onEvent",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, func: Function<'js>| {
            register_event(&ctx, None, Some(id.0), func)
        })?,
    )?;

    // Global hotkeys: fire as "hotkey" events with keyCode = the id
    // returned here (use unregisterHotKey to remove).
    let hotkey_state = state.clone();
    obj.set(
        "registerHotKey",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  mods: String,
                  key: String,
                  func: Function<'js>|
                  -> Result<i32, Error> {
                require_permission(&ctx, &hotkey_state, "hotkeys")?;
                let (modifiers, vk) =
                    parse_hotkey(&mods, &key).map_err(|m| js_err(&ctx, &m))?;
                let hid = {
                    let mut seq = hotkey_state.hotkey_seq.lock().unwrap();
                    *seq += 1;
                    *seq
                };
                engine_win::register_hotkey(id, hid, modifiers, vk)
                    .map_err(|e| js_err(&ctx, &format!("registerHotKey failed: {e}")))?;
                register_event(&ctx, Some("hotkey"), Some(id.0), func)?;
                Ok(hid)
            },
        )?,
    )?;
    let unregister_state = state.clone();
    obj.set(
        "unregisterHotKey",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, hid: i32| -> Result<bool, Error> {
                require_permission(&ctx, &unregister_state, "hotkeys")?;
                engine_win::unregister_hotkey(id, hid)
                    .map(|_| true)
                    .map_err(|e| js_err(&ctx, &format!("unregisterHotKey failed: {e}")))
            },
        )?,
    )?;

    Ok(obj)
}

/// Probe-write a scratch file in `dir`; returns "ok" or the error.
/// Used only to diagnose storage write denials from the child's side.
fn storage_probe_write(dir: &Path) -> String {
    let probe = dir.join(format!("fluidos-storage-probe-{}.txt", std::process::id()));
    match std::fs::write(&probe, b"probe") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            "ok".to_string()
        }
        Err(e) => format!("{e}"),
    }
}

/// Read a path's security descriptor back as SDDL (best-effort).
fn storage_readback_sddl(path: &Path) -> String {
    use std::ffi::c_void;
    #[link(name = "advapi32")]
    extern "system" {
        fn GetNamedSecurityInfoW(
            object_name: *const u16,
            object_type: u32,
            security_info: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            descriptor: *mut *mut c_void,
        ) -> u32;
        fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor: *const c_void,
            revision: u32,
            security_info: u32,
            out: *mut *mut u16,
        ) -> i32;
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }
    let path_wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let mut descriptor: *mut c_void = std::ptr::null_mut();
        let result = GetNamedSecurityInfoW(
            path_wide.as_ptr(),
            1,
            0x1 | 0x2 | 0x4 | 0x8,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        );
        if result != 0 || descriptor.is_null() {
            return format!("GetNamedSecurityInfoW failed ({result})");
        }
        let mut out: *mut u16 = std::ptr::null_mut();
        let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(descriptor, 1, 0x1 | 0x2, &mut out);
        if ok == 0 || out.is_null() {
            let _ = LocalFree(descriptor);
            return "Convert... failed".to_string();
        }
        let mut len = 0usize;
        while len < 8192 && *out.add(len) != 0 {
            len += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(out, len));
        let _ = LocalFree(out as *mut c_void);
        let _ = LocalFree(descriptor);
        text
    }
}

/// Own token integrity level RID (4096=Low, 8192=Medium, 12288=High),
/// as the child sees it — proves whether the sandbox token applied.
fn storage_token_rid() -> String {
    use std::ffi::c_void;
    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
        fn GetTokenInformation(
            token: *mut c_void,
            class: u32,
            buffer: *mut u8,
            length: u32,
            returned: *mut u32,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    unsafe {
        let mut token: *mut c_void = std::ptr::null_mut();
        // TOKEN_QUERY = 0x0008
        if OpenProcessToken(GetCurrentProcess(), 0x8, &mut token) == 0 || token.is_null() {
            return "OpenProcessToken failed".to_string();
        }
        let mut buffer = vec![0u8; 512];
        let mut returned: u32 = 0;
        // TokenIntegrityLevel = 25
        let ok = GetTokenInformation(token, 25, buffer.as_mut_ptr(), buffer.len() as u32, &mut returned);
        let _ = CloseHandle(token);
        if ok == 0 {
            return "GetTokenInformation failed".to_string();
        }
        // TOKEN_MANDATORY_LABEL: Sid pointer first; the SID lives in
        // this same buffer at the pointed-to offset.
        let sid_ptr = std::ptr::read_unaligned(buffer.as_ptr() as *const usize);
        let base = buffer.as_ptr() as usize;
        if sid_ptr < base || sid_ptr >= base + buffer.len() {
            return "SID pointer out of buffer".to_string();
        }
        let sid = std::slice::from_raw_parts(sid_ptr as *const u8, 64);
        let count = sid[1] as usize;
        if count == 0 || 8 + 4 * count > sid.len() {
            return "bad SID".to_string();
        }
        let last = 8 + 4 * (count - 1);
        let rid = u32::from_le_bytes([sid[last], sid[last + 1], sid[last + 2], sid[last + 3]]);
        let name = match rid {
            4096 => "Low",
            8192 => "Medium",
            12288 => "High",
            _ => "?",
        };
        format!("{rid}({name})")
    }
}

/// One-shot diagnostics for a failed storage write, appended to the
/// error so the experience log itself carries the evidence.
fn storage_diagnostics(path: &Path) -> String {
    let parent = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    format!(
        "[diag rid={} folder_sddl={} probe_data={} probe_temp={}]",
        storage_token_rid(),
        storage_readback_sddl(&parent),
        storage_probe_write(&parent),
        storage_probe_write(&std::env::temp_dir()),
    )
}

fn storage_load(path: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn storage_save(path: &Path, map: &HashMap<String, String>) -> CoreResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| err(format!("cannot create storage dir {}: {e}", parent.display())))?;
    }
    let text = serde_json::to_string(map)
        .map_err(|e| err(format!("cannot serialise storage: {e}")))?;
    std::fs::write(path, text).map_err(|e| {
        err(format!(
            "cannot write storage {}: {e} {}",
            path.display(),
            storage_diagnostics(path)
        ))
    })
}

fn make_storage_object<'js>(
    ctx: Ctx<'js>,
    state: &Arc<ScriptState>,
) -> Result<Object<'js>, Error> {
    let obj = Object::new(ctx.clone())?;
    let set_path = state.storage_path.clone();
    let set_state = state.clone();
    obj.set(
        "set",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>, key: String, value: String| -> Result<bool, Error> {
                let mut map = storage_load(&set_path);
                map.insert(key, value);
                let new_size = serde_json::to_string(&map).map(|t| t.len() as u64).unwrap_or(0);
                let quota = effective_disk_quota_bytes(&set_state);
                if new_size > quota {
                    tracing::warn!(target: "js", experience = %set_state.name, size = new_size, quota, "storage.set rejected: data disk quota exceeded");
                    return Err(js_err(
                        &ctx,
                        &format!("storage.set failed: data disk quota exceeded ({new_size} bytes; limit {quota} bytes) — delete some storage or raise the Disk limit in the launcher"),
                    ));
                }
                storage_save(&set_path, &map)
                    .map_err(|e| js_err(&ctx, &format!("storage.set failed: {e}")))?;
                Ok(true)
            },
        )?,
    )?;
    let get_path = state.storage_path.clone();
    obj.set(
        "get",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, key: String| -> Result<Value<'js>, Error> {
                match storage_load(&get_path).get(&key).cloned() {
                    Some(v) => v.into_js(&ctx),
                    None => Ok(Value::new_null(ctx)),
                }
            },
        )?,
    )?;
    let del_path = state.storage_path.clone();
    obj.set(
        "delete",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>, key: String| -> Result<bool, Error> {
                let mut map = storage_load(&del_path);
                let existed = map.remove(&key).is_some();
                if existed {
                    storage_save(&del_path, &map)
                        .map_err(|e| js_err(&ctx, &format!("storage.delete failed: {e}")))?;
                }
                Ok(existed)
            },
        )?,
    )?;
    let keys_path = state.storage_path.clone();
    obj.set(
        "keys",
        Function::new(ctx.clone(), move |_ctx: Ctx<'_>| -> Vec<String> {
            let mut keys: Vec<String> = storage_load(&keys_path).into_keys().collect();
            keys.sort();
            keys
        })?,
    )?;
    let clear_path = state.storage_path.clone();
    obj.set(
        "clear",
        Function::new(ctx.clone(), move |ctx: Ctx<'_>| -> Result<(), Error> {
            storage_save(&clear_path, &HashMap::new())
                .map_err(|e| js_err(&ctx, &format!("storage.clear failed: {e}")))
        })?,
    )?;
    Ok(obj)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn load_grants(path: &Path) -> Vec<String> {
    // permissions.json formats: legacy array ["network", ...] or
    // object {"grants": [...], "limits": {"fetch_mb": N, ...}}.
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let v: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let arr = match &v {
        serde_json::Value::Array(a) => Some(a.clone()),
        serde_json::Value::Object(_) => v.get("grants").and_then(|g| g.as_array().cloned()),
        _ => None,
    };
    arr.unwrap_or_default()
        .iter()
        .filter_map(|x| x.as_str().map(|s| s.to_string()))
        .collect()
}

/// Effective headless permission: explicit deny wins, then explicit
/// grant, else the scan default (entry contains an Engine.setAlive
/// call). Mirrors the launcher chip's effective state.
fn headless_effective(state: &ScriptState) -> bool {
    if let Ok(text) = std::fs::read_to_string(&state.grants_path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            let has = |key: &str, needle: &str| -> bool {
                match key {
                    "grants" => match &v {
                        serde_json::Value::Array(a) => {
                            a.iter().any(|x| x.as_str() == Some(needle))
                        }
                        _ => v
                            .get("grants")
                            .and_then(|g| g.as_array())
                            .map(|a| a.iter().any(|x| x.as_str() == Some(needle)))
                            .unwrap_or(false),
                    },
                    _ => v
                        .get(key)
                        .and_then(|g| g.as_array())
                        .map(|a| a.iter().any(|x| x.as_str() == Some(needle)))
                        .unwrap_or(false),
                }
            };
            if has("denies", "headless") {
                return false;
            }
            if has("grants", "headless") {
                return true;
            }
        }
    }
    std::fs::read_to_string(&state.entry_path)
        .map(|src| src.contains("Engine.setAlive"))
        .unwrap_or(false)
}

/// Gate a system capability. The per-experience permission toggles
/// (data/<name>/permissions.json, flipped in the launcher) are the single
/// source of truth: a capability runs only while its toggle is on.
fn require_permission(ctx: &Ctx, state: &ScriptState, capability: &str) -> Result<(), Error> {
    if load_grants(&state.grants_path).iter().any(|g| g == capability) {
        Ok(())
    } else {
        Err(js_err(
            ctx,
            &format!(
                "permission '{capability}' is turned off for this experience - enable it in the FluidOS launcher"
            ),
        ))
    }
}

/// Write gate for sandbox-off launches: while FLUIDOS_SANDBOX=0
/// (host sets it per launch), file/registry writes additionally
/// require the launcher's Write toggle (default off). Sandboxed
/// (or legacy direct-mode, env absent) writes are confined by the
/// sandbox/scoped paths and unaffected. storage.* is exempt.
fn require_write_allowed(ctx: &Ctx, state: &ScriptState) -> Result<(), Error> {
    let sandbox_off = std::env::var("FLUIDOS_SANDBOX").as_deref() == Ok("0");
    if sandbox_off && !load_grants(&state.grants_path).iter().any(|g| g == "write") {
        Err(js_err(
            ctx,
            "writes are blocked while the sandbox is off - enable the Write toggle in the FluidOS launcher (or re-enable the sandbox)",
        ))
    } else {
        Ok(())
    }
}

fn send_virtual_key(vk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    };
    let down = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: Default::default(),
                ..Default::default()
            },
        },
    };
    let up = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: KEYEVENTF_KEYUP,
                ..Default::default()
            },
        },
    };
    unsafe {
        SendInput(&[down, up], std::mem::size_of::<INPUT>() as i32);
    }
}

fn mm_enumerator() -> Result<windows::Win32::Media::Audio::IMMDeviceEnumerator, String> {
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};
    use windows_core::GUID;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        // MMDeviceEnumerator coclass {BCDE0395-E52F-467C-8E3D-C4579291692E}
        let clsid = GUID::from_u128(0xBCDE0395_E52F_467C_8E3D_C4579291692E);
        CoCreateInstance(&clsid, None, CLSCTX_ALL).map_err(|e| e.to_string())
    }
}

fn audio_endpoint_volume(
) -> Result<windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume, String> {
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{eMultimedia, eRender};
    use windows::Win32::System::Com::CLSCTX_ALL;
    let enumerator = mm_enumerator()?;
    unsafe {
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eMultimedia)
            .map_err(|e| e.to_string())?;
        let volume: IAudioEndpointVolume = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| e.to_string())?;
        Ok(volume)
    }
}

/// Read a NUL-terminated UTF-16 string from a raw pointer (OS-owned buffer;
/// we copy out and never free it — a tiny process-lifetime leak per call,
/// acceptable here and avoids PWSTR ownership differences across APIs).
fn wide_ptr_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut units: Vec<u16> = Vec::new();
    let mut offset = 0usize;
    loop {
        let unit = unsafe { *ptr.add(offset) };
        if unit == 0 {
            break;
        }
        units.push(unit);
        offset += 1;
        if offset >= 4096 {
            break;
        }
    }
    String::from_utf16_lossy(&units)
}

fn wide_slice_string(units: &[u16]) -> String {
    let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

fn env_var(name: &str) -> Option<String> {
    use windows::Win32::System::Environment::GetEnvironmentVariableW;
    use windows_core::PCWSTR;
    let name_wide = wide(name);
    unsafe {
        // windows 0.58: (name, Option<&mut [u16]>) -> u32, no size argument.
        // First call with None returns required size incl. terminating NUL.
        let size = GetEnvironmentVariableW(PCWSTR(name_wide.as_ptr()), None);
        if size == 0 {
            return None;
        }
        let mut buffer = vec![0u16; size as usize];
        let copied = GetEnvironmentVariableW(PCWSTR(name_wide.as_ptr()), Some(&mut buffer));
        if copied == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buffer[..copied as usize]))
    }
}

fn audio_device_ids(dataflow: windows::Win32::Media::Audio::EDataFlow) -> Result<Vec<String>, String> {
    use windows::Win32::Media::Audio::DEVICE_STATE_ACTIVE;
    let enumerator = mm_enumerator()?;
    unsafe {
        let collection = enumerator
            .EnumAudioEndpoints(dataflow, DEVICE_STATE_ACTIVE)
            .map_err(|e| e.to_string())?;
        let count = collection.GetCount().map_err(|e| e.to_string())?;
        let mut ids = Vec::new();
        for i in 0..count {
            let device = collection.Item(i).map_err(|e| e.to_string())?;
            let id = device.GetId().map_err(|e| e.to_string())?;
            ids.push(wide_ptr_string(id.0));
        }
        Ok(ids)
    }
}

fn default_output_id() -> Result<String, String> {
    use windows::Win32::Media::Audio::{eMultimedia, eRender};
    let enumerator = mm_enumerator()?;
    unsafe {
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eMultimedia)
            .map_err(|e| e.to_string())?;
        let id = device.GetId().map_err(|e| e.to_string())?;
        Ok(wide_ptr_string(id.0))
    }
}

fn is_elevated() -> Result<bool, String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ACCESS_MASK, TOKEN_ELEVATION};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = windows::Win32::Foundation::HANDLE::default();
        // TOKEN_QUERY = 8
        OpenProcessToken(GetCurrentProcess(), TOKEN_ACCESS_MASK(8), &mut token)
            .map_err(|e| e.to_string())?;
        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned: u32 = 0;
        let result = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        );
        let _ = CloseHandle(token);
        result.map_err(|e| e.to_string())?;
        Ok(elevation.TokenIsElevated != 0)
    }
}

fn os_version_string() -> Result<String, String> {
    // Registry first: GetVersionExW/RtlGetVersion apply the version
    // lie (6.2) to apps without a Win10+ compatibility manifest, and
    // the embedded manifest alone proved unreliable here. The
    // CurrentVersion key always holds the true numbers.
    const CV: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let major = registry_read_string("HKLM", CV, "CurrentMajorVersionNumber");
    let minor = registry_read_string("HKLM", CV, "CurrentMinorVersionNumber");
    let build = registry_read_string("HKLM", CV, "CurrentBuildNumber");
    if let (Ok(major), Ok(minor), Ok(build)) = (major, minor, build) {
        let csd = registry_read_string("HKLM", CV, "DisplayVersion").unwrap_or_default();
        return Ok(format!("{major}.{minor}.{build} {csd}").trim().to_string());
    }
    use windows::Win32::System::SystemInformation::{GetVersionExW, OSVERSIONINFOW};
    let mut info = OSVERSIONINFOW::default();
    info.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
    unsafe {
        GetVersionExW(&mut info).map_err(|e| e.to_string())?;
    }
    let csd = wide_slice_string(&info.szCSDVersion);
    Ok(format!(
        "{}.{}.{} {}",
        info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber, csd
    )
    .trim()
    .to_string())
}

fn drives_list() -> Vec<String> {
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    use windows_core::PCWSTR;
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1u32 << i) != 0 {
            let letter = (b'A' + i as u8) as char;
            let root = wide(&format!("{letter}:\\"));
            let kind = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
            let label = match kind {
                2 => "removable",
                3 => "fixed",
                4 => "network",
                5 => "cdrom",
                6 => "ramdisk",
                _ => "unknown",
            };
            out.push(format!("{letter}: {label}"));
        }
    }
    out
}

fn gpu_info() -> Result<(String, u64), String> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1};
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }.map_err(|e| e.to_string())?;
    let mut fallback: Option<(String, u64)> = None;
    for i in 0..8u32 {
        let adapter: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(i) } {
            Ok(a) => a,
            Err(_) => break,
        };
        let desc = unsafe { adapter.GetDesc1() }.map_err(|e| e.to_string())?;
        let name = wide_slice_string(&desc.Description);
        let mb = (desc.DedicatedVideoMemory / 1_048_576) as u64;
        if fallback.is_none() {
            fallback = Some((name.clone(), mb));
        }
        if mb > 0 {
            return Ok((name, mb));
        }
    }
    fallback.ok_or_else(|| "no GPU adapter found".to_string())
}

fn network_info() -> Result<(Vec<String>, bool, bool), String> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GET_ADAPTERS_ADDRESSES_FLAGS, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::Networking::WinSock::SOCKET_ADDRESS;
    let mut buffer = vec![0u8; 32768];
    let mut ipv4: Vec<String> = Vec::new();
    let mut wifi = false;
    let mut ethernet = false;
    unsafe {
        let mut size = buffer.len() as u32;
        let mut ret = GetAdaptersAddresses(
            0,
            GET_ADAPTERS_ADDRESSES_FLAGS(0),
            None,
            Some(buffer.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
            &mut size,
        );
        while ret == 111 {
            buffer.resize(size as usize, 0);
            size = buffer.len() as u32;
            ret = GetAdaptersAddresses(
                0,
                GET_ADAPTERS_ADDRESSES_FLAGS(0),
                None,
                Some(buffer.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            );
        }
        if ret != 0 {
            return Err(format!("GetAdaptersAddresses failed ({ret})"));
        }
        let mut cur = buffer.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            let adapter = &*cur;
            // MIB_IF_TYPE: 6 = ethernet, 71 = IEEE 802.11 (Wi-Fi)
            match adapter.IfType {
                71 => wifi = true,
                6 => ethernet = true,
                _ => {}
            }
            let mut uni = adapter.FirstUnicastAddress;
            while !uni.is_null() {
                let entry = &*uni;
                let base = (&entry.Address as *const SOCKET_ADDRESS) as *const u8;
                let family = *(base as *const u16);
                if family == 2 {
                    let b = std::slice::from_raw_parts(base.add(4), 4);
                    ipv4.push(format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]));
                }
                uni = entry.Next;
            }
            cur = adapter.Next;
        }
    }
    Ok((ipv4, wifi, ethernet))
}

struct DisplayInfo {
    name: String,
    primary: bool,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    dpi: u32,
}

unsafe extern "system" fn enum_display_proc(
    hmonitor: windows::Win32::Graphics::Gdi::HMONITOR,
    _hdc: windows::Win32::Graphics::Gdi::HDC,
    _clip: *mut windows::Win32::Foundation::RECT,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::BOOL {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFOEXW};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    unsafe {
        let list = &mut *(lparam.0 as *mut Vec<DisplayInfo>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmonitor, &mut info.monitorInfo).as_bool() {
            let rc = info.monitorInfo.rcMonitor;
            let (mut dx, mut dy) = (0u32, 0u32);
            let _ = GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            list.push(DisplayInfo {
                name: wide_slice_string(&info.szDevice),
                // MONITORINFOF_PRIMARY = 1
                primary: info.monitorInfo.dwFlags & 1 != 0,
                x: rc.left,
                y: rc.top,
                width: rc.right - rc.left,
                height: rc.bottom - rc.top,
                dpi: dx,
            });
        }
    }
    windows::Win32::Foundation::BOOL(1)
}

fn displays_info() -> Result<Vec<DisplayInfo>, String> {
    use windows::Win32::Foundation::LPARAM;
    use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC};
    let mut list: Vec<DisplayInfo> = Vec::new();
    let ok = unsafe {
        EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(enum_display_proc),
            LPARAM(&mut list as *mut Vec<DisplayInfo> as isize),
        )
    };
    if !ok.as_bool() {
        return Err("EnumDisplayMonitors failed".to_string());
    }
    Ok(list)
}

unsafe extern "system" fn enum_window_proc(
    hwnd: windows::Win32::Foundation::HWND,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::BOOL {
    use windows::Win32::Foundation::BOOL;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowTextLengthW, GetWindowTextW, IsWindowVisible};
    unsafe {
        let list = &mut *(lparam.0 as *mut Vec<String>);
        if list.len() >= 64 {
            return BOOL(0);
        }
        if IsWindowVisible(hwnd).as_bool() {
            let len = GetWindowTextLengthW(hwnd);
            if len > 0 {
                let mut buffer = vec![0u16; len as usize + 1];
                let copied = GetWindowTextW(hwnd, &mut buffer);
                if copied > 0 {
                    let title = String::from_utf16_lossy(&buffer[..copied.min(len) as usize]);
                    if !title.trim().is_empty() {
                        list.push(title);
                    }
                }
            }
        }
    }
    BOOL(1)
}

fn list_window_titles() -> Vec<String> {
    use windows::Win32::Foundation::LPARAM;
    use windows::Win32::UI::WindowsAndMessaging::EnumWindows;
    let mut list: Vec<String> = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(enum_window_proc),
            LPARAM(&mut list as *mut Vec<String> as isize),
        );
    }
    list
}

fn process_entries() -> Result<Vec<(u32, String)>, String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, CREATE_TOOLHELP_SNAPSHOT_FLAGS,
        PROCESSENTRY32W,
    };
    unsafe {
        // TH32CS_SNAPPROCESS = 2
        let snapshot = CreateToolhelp32Snapshot(CREATE_TOOLHELP_SNAPSHOT_FLAGS(2), 0)
            .map_err(|e| e.to_string())?;
        let mut entry = PROCESSENTRY32W::default();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut entries: Vec<(u32, String)> = Vec::new();
        let mut result = Process32FirstW(snapshot, &mut entry);
        while result.is_ok() {
            entries.push((entry.th32ProcessID, wide_slice_string(&entry.szExeFile)));
            if entries.len() >= 8192 {
                break;
            }
            result = Process32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
        Ok(entries)
    }
}

fn process_names() -> Result<(u32, Vec<String>), String> {
    let entries = process_entries()?;
    let count = entries.len() as u32;
    Ok((count, entries.into_iter().take(24).map(|e| e.1).collect()))
}

thread_local! {
    static LAST_CPU_TIMES: RefCell<Option<(u64, u64, u64)>> = const { RefCell::new(None) };
}

fn cpu_percent() -> f32 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetSystemTimes;
    unsafe {
        let mut idle = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut kernel = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut user = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        if GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).is_err() {
            return 0.0;
        }
        let pack = |t: &FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
        let now = (pack(&idle), pack(&kernel), pack(&user));
        let percent = LAST_CPU_TIMES.with(|cell| {
            let mut guard = cell.borrow_mut();
            let result = match *guard {
                Some((pi, pk, pu)) => {
                    let total = (now.1 + now.2).saturating_sub(pk + pu);
                    let busy = total.saturating_sub(now.0.saturating_sub(pi));
                    if total > 0 {
                        (busy as f32 / total as f32 * 100.0).clamp(0.0, 100.0)
                    } else {
                        0.0
                    }
                }
                None => 0.0,
            };
            *guard = Some(now);
            result
        });
        percent
    }
}

fn fill_wide(dst: &mut [u16], text: &str) {
    let mut count = 0;
    for unit in text.encode_utf16() {
        if count + 1 >= dst.len() {
            break;
        }
        dst[count] = unit;
        count += 1;
    }
    dst[count] = 0;
}

fn notify_balloon(hwnd_usize: usize, title: &str, body: &str) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::{Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW};
    use windows::Win32::UI::WindowsAndMessaging::{LoadIconW, IDI_APPLICATION};
    unsafe {
        if hwnd_usize == 0 {
            tracing::warn!("notify: no owner window (experience has created none yet)");
            return false;
        }
        let Ok(icon) = LoadIconW(None, IDI_APPLICATION) else {
            tracing::warn!("notify: LoadIconW failed");
            return false;
        };
        let mut data: NOTIFYICONDATAW = core::mem::zeroed();
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = HWND(hwnd_usize as *mut core::ffi::c_void);
        data.uID = 77;
        data.uFlags = NIF_ICON | NIF_INFO;
        data.hIcon = icon;
        fill_wide(&mut data.szTip, "FluidOS");
        fill_wide(&mut data.szInfo, body);
        fill_wide(&mut data.szInfoTitle, title);
        if Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
            // NOTIFYICONDATAW contains HWND (*mut c_void), which is not Send,
            // so the cleanup thread captures only the raw hwnd as usize and
            // rebuilds a minimal struct (cbSize/hWnd/uID identify the icon).
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(5));
                unsafe {
                    let mut delete_data: NOTIFYICONDATAW = core::mem::zeroed();
                    delete_data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                    delete_data.hWnd = HWND(hwnd_usize as *mut core::ffi::c_void);
                    delete_data.uID = 77;
                    let _ = Shell_NotifyIconW(NIM_DELETE, &delete_data);
                }
            });
            true
        } else {
            let error = std::io::Error::last_os_error();
            tracing::warn!(error = %error, "notify: Shell_NotifyIconW(NIM_ADD) failed");
            false
        }
    }
}

fn screenshot_bmp(path: &Path) -> Result<(), String> {
    screenshot_bmp_region(path, 0, 0, 0, 0)
}

/// Screenshot a screen region (or the full screen when w/h <= 0) to a BMP.
/// Region is clamped to the screen bounds.
fn screenshot_bmp_region(path: &Path, region_x: i32, region_y: i32, region_w: i32, region_h: i32) -> Result<(), String> {
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, DIB_RGB_COLORS, SRCCOPY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.0.is_null() {
            let _ = ReleaseDC(None, screen_dc);
            return Err("CreateCompatibleDC failed".to_string());
        }
        let screen_w = GetSystemMetrics(SM_CXSCREEN).max(1);
        let screen_h = GetSystemMetrics(SM_CYSCREEN).max(1);
        let (src_x, src_y, width, height) = if region_w > 0 && region_h > 0 {
            let x0 = region_x.clamp(0, screen_w - 1);
            let y0 = region_y.clamp(0, screen_h - 1);
            let x1 = region_x.saturating_add(region_w).clamp(x0 + 1, screen_w);
            let y1 = region_y.saturating_add(region_h).clamp(y0 + 1, screen_h);
            (x0, y0, x1 - x0, y1 - y0)
        } else {
            (0, 0, screen_w, screen_h)
        };
        let bitmap = CreateCompatibleBitmap(screen_dc, width, height);
        if bitmap.0.is_null() {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return Err("CreateCompatibleBitmap failed".to_string());
        }
        let _ = SelectObject(mem_dc, bitmap);
        if let Err(e) = BitBlt(mem_dc, 0, 0, width, height, screen_dc, src_x, src_y, SRCCOPY) {
            let _ = DeleteObject(bitmap);
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return Err(e.to_string());
        }
        let mut info: BITMAPINFO = core::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<windows::Win32::Graphics::Gdi::BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = -height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        GetDIBits(
            mem_dc,
            bitmap,
            0,
            height as u32,
            Some(pixels.as_mut_ptr() as *mut core::ffi::c_void),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(bitmap);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        let data_size = pixels.len() as u32;
        let mut out: Vec<u8> = Vec::with_capacity(54 + pixels.len());
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&(54 + data_size).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&(-height).to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&data_size.to_le_bytes());
        out.extend_from_slice(&2835i32.to_le_bytes());
        out.extend_from_slice(&2835i32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&pixels);
        std::fs::write(path, out).map_err(|e| format!("cannot write screenshot {path:?}: {e}"))?;
        Ok(())
    }
}

// --- Batch 2 capability helpers (files/network/audio/registry/wifi/...) ---
// Signatures verified against the windows-0.58 crate sources.

/// Resolve a script-supplied relative path inside the experience folder.
/// Absolute paths and `..` escapes are rejected.
fn scoped_path(state: &ScriptState, rel: &str) -> Result<PathBuf, String> {
    use std::path::Component;
    let candidate = Path::new(rel);
    for comp in candidate.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            _ => return Err(format!("path '{rel}' escapes the experience folder")),
        }
    }
    let base =
        std::fs::canonicalize(&state.base_dir).map_err(|e| format!("experience folder unavailable: {e}"))?;
    let joined = base.join(candidate);
    let mut existing = joined.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        match existing.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                existing.pop();
            }
            None => break,
        }
    }
    let mut resolved = std::fs::canonicalize(&existing).unwrap_or(existing);
    for part in tail.iter().rev() {
        resolved.push(part);
    }
    if !resolved.starts_with(&base) {
        return Err(format!("path '{rel}' escapes the experience folder"));
    }
    Ok(resolved)
}

/// Recursive listing relative to `root`, using `/` separators; dirs end with `/`.
fn walk_relative(root: &Path, dir: &Path, out: &mut Vec<String>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if rel.is_empty() {
            continue;
        }
        if path.is_dir() {
            out.push(format!("{rel}/"));
            walk_relative(root, &path, out)?;
        } else {
            out.push(rel);
        }
    }
    Ok(())
}

/// Shared ShellExecuteW runner. Returns true when the shell accepted the launch.
fn shell_execute(operation: Option<&str>, file: &str, params: Option<&str>) -> bool {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows_core::PCWSTR;
    let op = operation.map(wide).unwrap_or_default();
    let file_wide = wide(file);
    let params_wide = params.map(wide).unwrap_or_default();
    let h = unsafe {
        ShellExecuteW(
            None,
            if op.is_empty() { PCWSTR::null() } else { PCWSTR(op.as_ptr()) },
            PCWSTR(file_wide.as_ptr()),
            if params_wide.is_empty() { PCWSTR::null() } else { PCWSTR(params_wide.as_ptr()) },
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    h.0 as isize > 32
}

fn quote_arg(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\\\""))
}

/// Resolve an executable name via PATH and common Windows system folders.
fn find_executable(name: &str) -> Option<String> {
    let trimmed = name.trim().trim_matches('"');
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    let is_exe = trimmed.to_ascii_lowercase().ends_with(".exe");
    let candidates: Vec<PathBuf> = if path.components().count() > 1 {
        vec![path.to_path_buf()]
    } else {
        let mut list = Vec::new();
        if let Ok(path_env) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_env) {
                if !is_exe {
                    list.push(dir.join(format!("{trimmed}.exe")));
                } else {
                    list.push(dir.join(trimmed));
                }
            }
        }
        if let Ok(windir) = std::env::var("WINDIR") {
            let root = PathBuf::from(windir);
            for dir in [root.join("System32"), root] {
                if is_exe {
                    list.push(dir.join(trimmed));
                } else {
                    list.push(dir.join(format!("{trimmed}.exe")));
                }
            }
        }
        list
    };
    for c in candidates {
        if c.is_file() {
            return Some(c.to_string_lossy().into_owned());
        }
    }
    None
}

#[derive(Debug, Clone)]
struct InstalledApp {
    name: String,
    location: String,
    icon: String,
}

/// Read a REG_SZ / REG_EXPAND_SZ value from an open registry key.
fn reg_value_sz(key: windows::Win32::System::Registry::HKEY, value: &str) -> Option<String> {
    use windows::Win32::System::Registry::{RegQueryValueExW, REG_VALUE_TYPE};
    use windows_core::PCWSTR;
    let name_wide = wide(value);
    unsafe {
        let mut size: u32 = 0;
        let ret = RegQueryValueExW(
            key,
            PCWSTR(name_wide.as_ptr()),
            None,
            None,
            None,
            Some(&mut size),
        );
        if ret.0 != 0 || size == 0 || size > 65536 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let mut kind = REG_VALUE_TYPE(0);
        let mut copied = size;
        let ret = RegQueryValueExW(
            key,
            PCWSTR(name_wide.as_ptr()),
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr()),
            Some(&mut copied),
        );
        if ret.0 != 0 || (kind.0 != 1 && kind.0 != 2) {
            return None;
        }
        let units: Vec<u16> = buf[..copied as usize]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let text = wide_slice_string(&units);
        (!text.is_empty()).then_some(text)
    }
}

/// Enumerate installed apps from the Windows uninstall keys and App Paths.
fn installed_apps() -> Vec<InstalledApp> {
    use windows::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryInfoKeyW, HKEY, HKEY_CURRENT_USER,
        HKEY_LOCAL_MACHINE, KEY_READ,
    };
    use windows_core::{PCWSTR, PWSTR};
    let roots: [(HKEY, &str, bool); 4] = [
        (HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall", false),
        (HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall", false),
        (HKEY_CURRENT_USER, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall", false),
        (HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths", true),
    ];
    let mut apps: Vec<InstalledApp> = Vec::new();
    for (root, subkey, is_app_paths) in roots {
        let sub_wide = wide(subkey);
        unsafe {
            let mut key = HKEY(std::ptr::null_mut());
            if RegOpenKeyExW(root, PCWSTR(sub_wide.as_ptr()), 0, KEY_READ, &mut key).0 != 0 {
                continue;
            }
            let mut subkey_count = 0u32;
            let _ = RegQueryInfoKeyW(
                key,
                PWSTR::null(),
                None,
                None,
                Some(&mut subkey_count),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
            for i in 0..subkey_count.min(2048) {
                let mut buf = [0u16; 256];
                let mut len = buf.len() as u32;
                let ret = RegEnumKeyExW(
                    key,
                    i,
                    PWSTR(buf.as_mut_ptr()),
                    &mut len,
                    None,
                    PWSTR::null(),
                    None,
                    None,
                );
                if ret.0 != 0 {
                    break;
                }
                let child = wide_slice_string(&buf[..len as usize]);
                let child_wide = wide(&child);
                let mut child_key = HKEY(std::ptr::null_mut());
                if RegOpenKeyExW(key, PCWSTR(child_wide.as_ptr()), 0, KEY_READ, &mut child_key).0 != 0 {
                    continue;
                }
                let (name, location, icon) = if is_app_paths {
                    let exe = reg_value_sz(child_key, "")
                        .map(|v| v.trim().trim_matches('"').to_string())
                        .unwrap_or_default();
                    let label = child.strip_suffix(".exe").unwrap_or(&child).to_string();
                    (label, exe, String::new())
                } else {
                    if reg_value_sz(child_key, "SystemComponent").as_deref() == Some("1")
                        || reg_value_sz(child_key, "ParentKeyName").is_some()
                    {
                        let _ = RegCloseKey(child_key);
                        continue;
                    }
                    let name = reg_value_sz(child_key, "DisplayName").unwrap_or_default();
                    let location = reg_value_sz(child_key, "InstallLocation").unwrap_or_default();
                    let icon = reg_value_sz(child_key, "DisplayIcon")
                        .map(|v| v.split(',').next().unwrap_or("").trim().trim_matches('"').to_string())
                        .unwrap_or_default();
                    (name, location, icon)
                };
                let _ = RegCloseKey(child_key);
                if !name.trim().is_empty() {
                    apps.push(InstalledApp {
                        name: name.trim().to_string(),
                        location,
                        icon,
                    });
                }
            }
            let _ = RegCloseKey(key);
        }
    }
    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    let mut unique: Vec<InstalledApp> = Vec::new();
    for app in apps {
        if unique.len() >= 500 {
            break;
        }
        let dup = unique.iter().position(|u| u.name.to_lowercase() == app.name.to_lowercase());
        match dup {
            Some(idx) => {
                if unique[idx].location.is_empty() && !app.location.is_empty() {
                    unique[idx] = app;
                }
            }
            None => unique.push(app),
        }
    }
    unique
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Blocking HTTP/HTTPS GET via WinHTTP. Returns (status code, body text).
// --- Network core: buffered fetch / stream-to-disk / chunked stream ---

#[derive(Debug, Clone)]
struct NetOpts {
    method: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    proxy_system: bool,
    timeout_ms: i32,
    upgrade_ws: bool,
}

impl Default for NetOpts {
    fn default() -> Self {
        Self {
            method: "GET".to_string(),
            headers: Vec::new(),
            body: Vec::new(),
            proxy_system: false,
            timeout_ms: 0,
            upgrade_ws: false,
        }
    }
}

/// Effective byte caps: per-experience limits (permissions.json)
/// clamped by the global settings ceilings (settings.json).
struct NetLimits {
    buffer: u64,
    disk: u64,
    stream: u64,
}

fn parse_limits_value(v: &serde_json::Value) -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    let get = |k: &str| v.get("limits").and_then(|l| l.get(k)).and_then(|n| n.as_u64());
    (get("fetch_mb"), get("download_mb"), get("stream_mb"), get("disk_mb"))
}

fn effective_net_limits(state: &ScriptState) -> NetLimits {
    let text = std::fs::read_to_string(&state.grants_path).unwrap_or_default();
    let per: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    let (pf, pd, ps, _pk) = parse_limits_value(&per);
    let global = engine_core::settings::AppSettings::load_or_default(
        &engine_core::settings::AppSettings::path_next_to_exe(),
    );
    let pick = |per: Option<u64>, def: u64, ceiling: u64| -> u64 {
        per.unwrap_or(def).min(ceiling.max(1)).max(1) * 1024 * 1024
    };
    NetLimits {
        buffer: pick(pf, 10, global.fetch_mb),
        disk: pick(pd, 1024, global.download_mb),
        stream: pick(ps, 1024, global.stream_mb),
    }
}

/// Effective per-experience data-disk quota in bytes: the
/// per-experience `disk_mb` preset (permissions.json limits)
/// clamped by the global Settings ceiling. Presets only
/// (64/256/1024 MiB); enforced on storage.set.
fn effective_disk_quota_bytes(state: &ScriptState) -> u64 {
    let text = std::fs::read_to_string(&state.grants_path).unwrap_or_default();
    let per: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    let (_, _, _, pk) = parse_limits_value(&per);
    let global = engine_core::settings::AppSettings::load_or_default(
        &engine_core::settings::AppSettings::path_next_to_exe(),
    );
    let mb = pk
        .unwrap_or(256)
        .min(global.disk_limit_mb.max(64))
        .clamp(64, 1024);
    mb * 1024 * 1024
}

/// Audit trail for sensitive APIs: one INFO line per call into the
/// experience log (visible in launcher/log files, never on windows).
fn audit_call(state: &ScriptState, api: &str) {
    tracing::info!(target: "js", api = %api, experience = %state.name, "AUDIT sensitive API called");
}

fn parse_http_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("unsupported URL scheme in '{url}' (want http:// or https://)"));
    };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (
            h.to_string(),
            p.parse::<u16>().unwrap_or(if https { 443 } else { 80 }),
        ),
        _ => (hostport.to_string(), if https { 443 } else { 80 }),
    };
    if host.is_empty() {
        return Err(format!("missing host in '{url}'"));
    }
    Ok((https, host, port, path.to_string()))
}

struct HttpConn {
    session: *mut core::ffi::c_void,
    connect: *mut core::ffi::c_void,
    request: *mut core::ffi::c_void,
}

impl HttpConn {
    fn close(&self) {
        use windows::Win32::Networking::WinHttp::WinHttpCloseHandle;
        unsafe {
            for h in [self.request, self.connect, self.session] {
                if !h.is_null() {
                    let _ = WinHttpCloseHandle(h);
                }
            }
        }
    }
}

/// Open a WinHTTP request and receive response headers. Returns the
/// live connection (caller closes) plus the HTTP status code.
fn http_open(spec: &NetOpts, url: &str, extra_headers: &str) -> Result<(HttpConn, u32), String> {
    use windows::Win32::Networking::WinHttp::{
        WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReceiveResponse,
        WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
        WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS,
        WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET,
    };
    use windows_core::PCWSTR;
    let (https, host, port, path) = parse_http_url(url)?;
    let agent = wide("FluidOS/1.0");
    let host_wide = wide(&host);
    let path_wide = wide(&path);
    let method_wide = wide(&spec.method);
    let mut header_text = String::new();
    for (k, v) in &spec.headers {
        header_text.push_str(&format!("{k}: {v}\r\n"));
    }
    if !extra_headers.is_empty() {
        header_text.push_str(extra_headers);
    }
    // WinHTTP requires a Content-Length matching dwTotalLength when a
    // body buffer is passed to WinHttpSendRequest in one shot.
    if !spec.body.is_empty()
        && !spec
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-length"))
    {
        header_text.push_str(&format!("Content-Length: {}\r\n", spec.body.len()));
    }
    let headers_wide = wide(&header_text);
    unsafe {
        let session = WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            if spec.proxy_system {
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
            } else {
                WINHTTP_ACCESS_TYPE_NO_PROXY
            },
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err("WinHttpOpen failed".to_string());
        }
        let mut conn = HttpConn {
            session,
            connect: std::ptr::null_mut(),
            request: std::ptr::null_mut(),
        };
        if spec.timeout_ms > 0 {
            let _ = WinHttpSetTimeouts(
                session,
                spec.timeout_ms,
                spec.timeout_ms,
                spec.timeout_ms,
                spec.timeout_ms,
            );
        }
        let connect = WinHttpConnect(session, PCWSTR(host_wide.as_ptr()), port, 0);
        if connect.is_null() {
            conn.close();
            return Err("WinHttpConnect failed".to_string());
        }
        conn.connect = connect;
        let flags = if https {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let request = WinHttpOpenRequest(
            connect,
            PCWSTR(method_wide.as_ptr()),
            PCWSTR(path_wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        );
        if request.is_null() {
            conn.close();
            return Err("WinHttpOpenRequest failed".to_string());
        }
        conn.request = request;
        // WebSocket upgrade: WinHttpWebSocketCompleteUpgrade docs require
        // the request to be marked BEFORE sending, otherwise the server's
        // 101 response is rejected as ERROR_WINHTTP_INVALID_SERVER_RESPONSE.
        if spec.upgrade_ws {
            if let Err(e) = WinHttpSetOption(
                Some(request as *const core::ffi::c_void),
                WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET,
                None,
            ) {
                conn.close();
                return Err(format!("WinHttpSetOption(upgrade) failed: {e}"));
            }
        }
        let headers_arg: Option<&[u16]> = if header_text.is_empty() {
            None
        } else {
            // Drop the wide() trailing NUL: the windows crate passes
            // slice.len() as dwHeadersLength, and a NUL inside the
            // header block makes WinHttpSendRequest fail with
            // ERROR_INVALID_PARAMETER (0x80070057).
            let n = headers_wide.len().saturating_sub(1);
            Some(&headers_wide[..n])
        };
        let body_ptr: Option<*const core::ffi::c_void> = if spec.body.is_empty() {
            None
        } else {
            Some(spec.body.as_ptr() as *const core::ffi::c_void)
        };
        let sent = (|| -> Result<(), String> {
            WinHttpSendRequest(
                request,
                headers_arg,
                body_ptr,
                spec.body.len() as u32,
                spec.body.len() as u32,
                0,
            )
            .map_err(|e| e.to_string())?;
            WinHttpReceiveResponse(request, std::ptr::null_mut()).map_err(|e| e.to_string())?;
            Ok(())
        })();
        if let Err(e) = sent {
            conn.close();
            return Err(e);
        }
        // Status code (WINHTTP_QUERY_STATUS_CODE = 19).
        let mut status_buf = vec![0u16; 32];
        let mut status_len = (status_buf.len() * 2) as u32;
        let mut status_index = 0u32;
        let status = match WinHttpQueryHeaders(
            request,
            19,
            PCWSTR::null(),
            Some(status_buf.as_mut_ptr() as *mut core::ffi::c_void),
            &mut status_len,
            &mut status_index,
        ) {
            Ok(()) => {
                let chars = (status_len as usize / 2).min(status_buf.len());
                String::from_utf16_lossy(&status_buf[..chars]).trim().parse::<u32>().unwrap_or(0)
            }
            Err(_) => 0,
        };
        Ok((conn, status))
    }
}

/// Read the response body in 64 KiB chunks, handing each chunk to
/// `sink`. Fails when the running total would exceed `cap` bytes
/// (the offending chunk is not delivered).
fn http_read_chunks<F>(request: *mut core::ffi::c_void, cap: u64, sink: &mut F) -> Result<u64, String>
where
    F: FnMut(&[u8]) -> Result<(), String>,
{
    use windows::Win32::Networking::WinHttp::WinHttpReadData;
    let mut total: u64 = 0;
    let mut chunk = vec![0u8; 65536];
    unsafe {
        loop {
            let mut read: u32 = 0;
            WinHttpReadData(
                request,
                chunk.as_mut_ptr() as *mut core::ffi::c_void,
                chunk.len() as u32,
                &mut read,
            )
            .map_err(|e| e.to_string())?;
            if read == 0 {
                break;
            }
            total += read as u64;
            if total > cap {
                return Err(format!(
                    "response exceeds the size limit for this experience ({} bytes read so far, limit {cap} bytes)",
                    total - read as u64
                ));
            }
            sink(&chunk[..read as usize])?;
        }
    }
    Ok(total)
}

fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for triple in data.chunks(3) {
        let b0 = triple[0] as u32;
        let b1 = *triple.get(1).unwrap_or(&0) as u32;
        let b2 = *triple.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if triple.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if triple.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn websocket_key() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEED: AtomicU64 = AtomicU64::new(0);
    let counter = SEED.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut x = nanos ^ counter ^ ((std::process::id() as u64) << 32) ^ 0x2545_F491_4F6C_DD1D;
    let mut bytes = [0u8; 16];
    for b in bytes.iter_mut() {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        *b = (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8;
    }
    base64_encode(&bytes)
}

/// Close and forget one registered WebSocket. Returns true if it existed.
fn close_websocket_entry(
    sockets: &Arc<std::sync::Mutex<HashMap<u64, (usize, usize, usize)>>>,
    id: u64,
) -> bool {
    use windows::Win32::Networking::WinHttp::{WinHttpCloseHandle, WinHttpWebSocketClose};
    let entry = sockets.lock().map(|mut m| m.remove(&id)).unwrap_or(None);
    match entry {
        Some((session, connect, socket)) => {
            unsafe {
                let _ = WinHttpWebSocketClose(socket as *const core::ffi::c_void, 1000, None, 0);
                for h in [socket, connect, session] {
                    if h != 0 {
                        let _ = WinHttpCloseHandle(h as *mut core::ffi::c_void);
                    }
                }
            }
            true
        }
        None => false,
    }
}

fn value_bytes(ctx: &Ctx, value: &Value) -> Result<Vec<u8>, String> {
    if let Some(s) = value.as_string() {
        return s
            .to_string_lossy()
            .map(|t| t.into_bytes())
            .map_err(|e| e.to_string());
    }
    if let Ok(ta) = rquickjs::TypedArray::<u8>::from_value(value.clone()) {
        return Ok(unsafe { ta.as_slice() }.to_vec());
    }
    if let Some(ab) = rquickjs::ArrayBuffer::from_value(value.clone()) {
        if let Some(raw) = ab.as_raw() {
            return Ok(unsafe { raw.as_ref() }.to_vec());
        }
    }
    if let Ok(arr) = rquickjs::Array::from_value(value.clone()) {
        let mut out = Vec::new();
        for i in 0..arr.len() {
            let n: i64 = arr.get(i).map_err(|e| e.to_string())?;
            out.push(n.clamp(0, 255) as u8);
        }
        return Ok(out);
    }
    let _ = ctx;
    Err("body must be a string, Uint8Array, ArrayBuffer, or array of bytes".to_string())
}

fn parse_net_opts<'js>(ctx: &Ctx<'js>, raw: Option<&Value<'js>>) -> Result<NetOpts, String> {
    let mut opts = NetOpts::default();
    let Some(v) = raw else {
        return Ok(opts);
    };
    if v.is_undefined() || v.is_null() {
        return Ok(opts);
    }
    let obj = v
        .as_object()
        .ok_or_else(|| "fetch options must be an object".to_string())?;
    if let Some(m) = get_opt::<String>(obj, "method")? {
        let upper = m.to_ascii_uppercase();
        match upper.as_str() {
            "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" => opts.method = upper,
            _ => return Err(format!("unsupported fetch method '{m}'")),
        }
    }
    if let Some(hobj) = get_opt::<Object>(obj, "headers")? {
        for key in hobj.keys::<String>() {
            if let Ok(k) = key {
                let val: String = hobj.get(k.clone()).map_err(|e| e.to_string())?;
                opts.headers.push((k, val));
            }
        }
    }
    if let Some(b) = get_opt::<Value>(obj, "body")? {
        if !b.is_undefined() && !b.is_null() {
            opts.body = value_bytes(ctx, &b)?;
        }
    }
    if let Some(p) = get_opt::<bool>(obj, "proxy")? {
        opts.proxy_system = p;
    }
    if let Some(t) = get_opt::<i64>(obj, "timeoutMs")? {
        opts.timeout_ms = t.clamp(0, 600_000) as i32;
    }
    Ok(opts)
}

/// Resolve a download destination inside data/<experience>/.
/// Relative paths only; escapes are rejected.
fn download_path(state: &ScriptState, rel: &str) -> Result<PathBuf, String> {
    use std::path::Component;
    let candidate = Path::new(rel);
    let mut clean = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => {
                return Err(format!(
                    "download destination '{rel}' must be a relative path inside the experience data folder"
                ))
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err("download destination must name a file".to_string());
    }
    let root = state
        .grants_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    Ok(root.join(clean))
}
fn mci_command(command: &str) -> u32 {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Media::Multimedia::mciSendStringW;
    use windows_core::PCWSTR;
    let cmd = wide(command);
    let mut buf = vec![0u16; 256];
    unsafe { mciSendStringW(PCWSTR(cmd.as_ptr()), Some(&mut buf), HWND::default()) }
}

fn audio_play_file(path: &Path) -> Result<(), String> {
    if path.to_string_lossy().contains('"') {
        return Err("audio path may not contain a quote character".to_string());
    }
    let _ = mci_command("stop fluidosAudio");
    let _ = mci_command("close fluidosAudio");
    let open = format!("open \"{}\" type mpegvideo alias fluidosAudio", path.display());
    let ret = mci_command(&open);
    if ret != 0 {
        return Err(format!("could not open audio file (MCI error {ret})"));
    }
    let ret = mci_command("play fluidosAudio");
    if ret != 0 {
        return Err(format!("could not play audio file (MCI error {ret})"));
    }
    Ok(())
}

fn audio_stop() -> bool {
    let _ = mci_command("stop fluidosAudio");
    mci_command("close fluidosAudio") == 0
}

fn registry_root(name: &str) -> Result<windows::Win32::System::Registry::HKEY, String> {
    use windows::Win32::System::Registry::*;
    Ok(match name.trim().to_ascii_uppercase().as_str() {
        "HKCU" | "HKEY_CURRENT_USER" => HKEY_CURRENT_USER,
        "HKLM" | "HKEY_LOCAL_MACHINE" => HKEY_LOCAL_MACHINE,
        "HKCR" | "HKEY_CLASSES_ROOT" => HKEY_CLASSES_ROOT,
        "HKU" | "HKEY_USERS" => HKEY_USERS,
        "HKCC" | "HKEY_CURRENT_CONFIG" => HKEY_CURRENT_CONFIG,
        other => {
            return Err(format!(
                "unknown registry root '{other}' (want HKCU/HKLM/HKCR/HKU/HKCC)"
            ))
        }
    })
}

fn registry_read_string(root: &str, subkey: &str, value: &str) -> Result<String, String> {
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, KEY_READ, REG_VALUE_TYPE,
    };
    use windows_core::PCWSTR;
    let root_key = registry_root(root)?;
    let sub_wide = wide(subkey);
    let name_wide = wide(value);
    unsafe {
        let mut key = HKEY(std::ptr::null_mut());
        let ret = RegOpenKeyExW(root_key, PCWSTR(sub_wide.as_ptr()), 0, KEY_READ, &mut key);
        if ret.0 != 0 {
            return Err(format!("cannot open registry key '{subkey}' (error {})", ret.0));
        }
        let outcome: Result<String, String> = (|| {
            let mut size: u32 = 0;
            let ret = RegQueryValueExW(
                key,
                PCWSTR(name_wide.as_ptr()),
                None,
                None,
                None,
                Some(&mut size),
            );
            if ret.0 != 0 {
                return Err(format!("registry value '{value}' not found (error {})", ret.0));
            }
            let mut buf = vec![0u8; size.max(1) as usize];
            let mut kind = REG_VALUE_TYPE(0);
            let mut copied = size;
            let ret = RegQueryValueExW(
                key,
                PCWSTR(name_wide.as_ptr()),
                None,
                Some(&mut kind),
                Some(buf.as_mut_ptr()),
                Some(&mut copied),
            );
            if ret.0 != 0 {
                return Err(format!("cannot read registry value '{value}' (error {})", ret.0));
            }
            match kind.0 {
                1 => {
                    // REG_SZ: UTF-16LE, NUL-terminated.
                    let units: Vec<u16> = buf[..copied as usize]
                        .chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .collect();
                    Ok(wide_slice_string(&units))
                }
                4 => {
                    // REG_DWORD
                    let mut b = [0u8; 4];
                    let take = copied.min(4) as usize;
                    b[..take].copy_from_slice(&buf[..take]);
                    Ok(u32::from_le_bytes(b).to_string())
                }
                other => Err(format!(
                    "registry value '{value}' has unsupported type {other} (want REG_SZ/REG_DWORD)"
                )),
            }
        })();
        let _ = RegCloseKey(key);
        outcome
    }
}

fn registry_write_value(
    root: &str,
    subkey: &str,
    value: &str,
    kind: windows::Win32::System::Registry::REG_VALUE_TYPE,
    data: &[u8],
) -> Result<(), String> {
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, KEY_WRITE, REG_OPEN_CREATE_OPTIONS,
    };
    use windows_core::PCWSTR;
    let root_key = registry_root(root)?;
    let sub_wide = wide(subkey);
    let name_wide = wide(value);
    unsafe {
        let mut key = HKEY(std::ptr::null_mut());
        let ret = RegCreateKeyExW(
            root_key,
            PCWSTR(sub_wide.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPEN_CREATE_OPTIONS(0),
            KEY_WRITE,
            None,
            &mut key,
            None,
        );
        if ret.0 != 0 {
            return Err(format!("cannot create registry key '{subkey}' (error {})", ret.0));
        }
        let ret = RegSetValueExW(key, PCWSTR(name_wide.as_ptr()), 0, kind, Some(data));
        let _ = RegCloseKey(key);
        if ret.0 != 0 {
            return Err(format!("cannot write registry value '{value}' (error {})", ret.0));
        }
        Ok(())
    }
}

fn registry_write_string(root: &str, subkey: &str, value: &str, text: &str) -> Result<(), String> {
    use windows::Win32::System::Registry::REG_VALUE_TYPE;
    let units = wide(text);
    let mut bytes = Vec::with_capacity(units.len() * 2);
    for u in &units {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    registry_write_value(root, subkey, value, REG_VALUE_TYPE(1), &bytes)
}

fn registry_write_dword(root: &str, subkey: &str, value: &str, number: u32) -> Result<(), String> {
    use windows::Win32::System::Registry::REG_VALUE_TYPE;
    registry_write_value(root, subkey, value, REG_VALUE_TYPE(4), &number.to_le_bytes())
}

struct WifiInfo {
    ssid: String,
    profile: String,
    signal: u32,
    connected: bool,
}

fn wlan_open() -> Result<windows::Win32::Foundation::HANDLE, String> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::NetworkManagement::WiFi::WlanOpenHandle;
    unsafe {
        let mut handle = HANDLE::default();
        let mut negotiated: u32 = 0;
        let ret = WlanOpenHandle(2, None, &mut negotiated, &mut handle);
        if ret != 0 {
            return Err(format!("WlanOpenHandle failed ({ret})"));
        }
        Ok(handle)
    }
}

fn wlan_interface_guids(
    handle: windows::Win32::Foundation::HANDLE,
) -> Result<Vec<windows_core::GUID>, String> {
    use windows::Win32::NetworkManagement::WiFi::{
        WlanEnumInterfaces, WlanFreeMemory, WLAN_INTERFACE_INFO_LIST,
    };
    unsafe {
        let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        let ret = WlanEnumInterfaces(handle, None, &mut list);
        if ret != 0 || list.is_null() {
            return Err(format!("WlanEnumInterfaces failed ({ret})"));
        }
        let count = (*list).dwNumberOfItems as usize;
        // InterfaceInfo is a [..; 1] placeholder array at the first element.
        let infos = std::slice::from_raw_parts((*list).InterfaceInfo.as_ptr(), count.max(1));
        let guids: Vec<windows_core::GUID> =
            infos.iter().take(count).map(|i| i.InterfaceGuid).collect();
        WlanFreeMemory(list as *const core::ffi::c_void);
        Ok(guids)
    }
}

fn wifi_info() -> Result<WifiInfo, String> {
    use windows::Win32::NetworkManagement::WiFi::{
        WlanCloseHandle, WlanFreeMemory, WlanQueryInterface, WLAN_CONNECTION_ATTRIBUTES,
        wlan_intf_opcode_current_connection,
    };
    unsafe {
        let handle = wlan_open()?;
        let outcome: Result<WifiInfo, String> = (|| {
            let guids = wlan_interface_guids(handle)?;
            for guid in &guids {
                let mut size: u32 = 0;
                let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
                let ret = WlanQueryInterface(
                    handle,
                    guid,
                    wlan_intf_opcode_current_connection,
                    None,
                    &mut size,
                    &mut data,
                    None,
                );
                if ret == 0
                    && !data.is_null()
                    && (size as usize) >= std::mem::size_of::<WLAN_CONNECTION_ATTRIBUTES>()
                {
                    let attrs = &*(data as *const WLAN_CONNECTION_ATTRIBUTES);
                    let ssid_len =
                        (attrs.wlanAssociationAttributes.dot11Ssid.uSSIDLength as usize).min(32);
                    let ssid_bytes = &attrs.wlanAssociationAttributes.dot11Ssid.ucSSID[..ssid_len];
                    let info = WifiInfo {
                        ssid: String::from_utf8_lossy(ssid_bytes).into_owned(),
                        profile: wide_slice_string(&attrs.strProfileName),
                        signal: attrs.wlanAssociationAttributes.wlanSignalQuality,
                        connected: attrs.isState.0 == 1,
                    };
                    WlanFreeMemory(data);
                    return Ok(info);
                }
                if !data.is_null() {
                    WlanFreeMemory(data);
                }
            }
            Err("no Wi-Fi interface is connected".to_string())
        })();
        let _ = WlanCloseHandle(handle, None);
        outcome
    }
}

fn wifi_connect(ssid: &str, password: Option<&str>) -> Result<(), String> {
    use windows::Win32::Foundation::BOOL;
    use windows::Win32::NetworkManagement::WiFi::{
        WlanCloseHandle, WlanConnect, WlanSetProfile, DOT11_BSS_TYPE, DOT11_SSID,
        WLAN_CONNECTION_PARAMETERS, wlan_connection_mode_profile,
    };
    use windows_core::PCWSTR;
    let key = match password {
        Some(p) if !p.is_empty() => format!(
            "<sharedKey><keyType>passPhrase</keyType><protected>false</protected><keyMaterial>{}</keyMaterial></sharedKey>",
            xml_escape(p)
        ),
        _ => String::new(),
    };
    let profile_xml = format!(
        "<?xml version=\"1.0\"?><WLANProfile xmlns=\"http://www.microsoft.com/networking/WLAN/profile/v1\"><name>{}</name><SSIDConfig><SSID><name>{}</name></SSID></SSIDConfig><connectionType>ESS</connectionType><connectionMode>auto</connectionMode><MSM><security><authEncryption><authentication>WPA2PSK</authentication><encryption>AES</encryption><useOneX>false</useOneX></authEncryption>{}</security></MSM></WLANProfile>",
        xml_escape(ssid),
        xml_escape(ssid),
        key
    );
    unsafe {
        let handle = wlan_open()?;
        let outcome: Result<(), String> = (|| {
            let guids = wlan_interface_guids(handle)?;
            let guid = guids
                .first()
                .ok_or_else(|| "no Wi-Fi interface found".to_string())?;
            let xml_wide = wide(&profile_xml);
            let mut reason: u32 = 0;
            let ret = WlanSetProfile(
                handle,
                guid,
                0,
                PCWSTR(xml_wide.as_ptr()),
                PCWSTR::null(),
                BOOL(1),
                None,
                &mut reason,
            );
            if ret != 0 {
                return Err(format!("WlanSetProfile failed ({ret}, reason {reason})"));
            }
            let ssid_bytes = ssid.as_bytes();
            if ssid_bytes.len() > 32 {
                return Err("SSID too long".to_string());
            }
            let mut dot11 = DOT11_SSID::default();
            dot11.uSSIDLength = ssid_bytes.len() as u32;
            dot11.ucSSID[..ssid_bytes.len()].copy_from_slice(ssid_bytes);
            let ssid_wide = wide(ssid);
            let params = WLAN_CONNECTION_PARAMETERS {
                wlanConnectionMode: wlan_connection_mode_profile,
                strProfile: PCWSTR(ssid_wide.as_ptr()),
                pDot11Ssid: &mut dot11,
                pDesiredBssidList: std::ptr::null_mut(),
                dot11BssType: DOT11_BSS_TYPE(0),
                dwFlags: 0,
            };
            let ret = WlanConnect(handle, guid, &params, None);
            if ret != 0 {
                return Err(format!("WlanConnect failed ({ret})"));
            }
            Ok(())
        })();
        let _ = WlanCloseHandle(handle, None);
        outcome
    }
}

fn run_powershell(script: &str) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    // CREATE_NO_WINDOW so no console flashes behind the GUI app.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = std::process::Command::new("powershell")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .map_err(|e| format!("cannot run powershell: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "powershell failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// In-process WMI connection to root\WMI. Brightness used to shell out
/// to PowerShell, which the sandbox job (1 process) rejects with
/// ERROR_NOT_ENOUGH_QUOTA; COM stays inside the child process.
fn wmi_services() -> Result<windows::Win32::System::Wmi::IWbemServices, String> {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoInitializeSecurity, CoSetProxyBlanket, CLSCTX_ALL,
        COINIT_MULTITHREADED, RPC_C_AUTHN_LEVEL_CONNECT, RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
        RPC_C_IMP_LEVEL_IMPERSONATE,
    };
    use windows::Win32::System::Wmi::{IWbemContext, IWbemLocator, WbemLocator};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        // WMI/DCOM needs a process-wide security blanket (connect-level
        // auth, impersonation) or queries can come back silently empty.
        // Once per process; later calls would return RPC_E_TOO_LATE.
        static WMI_SECURITY: std::sync::Once = std::sync::Once::new();
        WMI_SECURITY.call_once(|| {
            match CoInitializeSecurity(
                windows::Win32::Security::PSECURITY_DESCRIPTOR(core::ptr::null_mut()),
                -1,
                None,
                None,
                RPC_C_AUTHN_LEVEL_CONNECT,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                windows::Win32::System::Com::EOLE_AUTHENTICATION_CAPABILITIES(0),
                None,
            ) {
                Ok(()) => tracing::info!("wmi: CoInitializeSecurity ok"),
                Err(e) => tracing::warn!(
                    code = e.code().0,
                    "wmi: CoInitializeSecurity failed (too late if other COM ran first; per-proxy blanket below still applies)"
                ),
            }
        });
        let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_ALL)
            .map_err(|e| format!("CoCreateInstance(WbemLocator): {e}"))?;
        let services = locator
            .ConnectServer(
                &windows_core::BSTR::from("root\\WMI"),
                &windows_core::BSTR::new(),
                &windows_core::BSTR::new(),
                &windows_core::BSTR::new(),
                0,
                &windows_core::BSTR::new(),
                Option::<&IWbemContext>::None,
            )
            .map_err(|e| format!("WMI ConnectServer(root\\WMI): {e}"))?;
        // Per-proxy blanket (works even when the process-wide
        // CoInitializeSecurity above lost the race to earlier COM
        // init): WINNT auth service (10), no authz service (0),
        // packet-privacy auth level, impersonation. Without an
        // impersonate-level blanket, ExecQuery Next on root\\WMI
        // fails WBEM_E_ACCESS_DENIED (0x80041003) with empty results.
        match CoSetProxyBlanket(
            &services,
            10,
            0,
            windows_core::PCWSTR::null(),
            RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            windows::Win32::System::Com::EOLE_AUTHENTICATION_CAPABILITIES(0),
        ) {
            Ok(()) => tracing::info!("wmi: CoSetProxyBlanket ok"),
            Err(e) => tracing::warn!(code = e.code().0, "wmi: CoSetProxyBlanket failed"),
        }
        Ok(services)
    }
}

fn wmi_first_instance(
    services: &windows::Win32::System::Wmi::IWbemServices,
    query: &str,
) -> Result<windows::Win32::System::Wmi::IWbemClassObject, String> {
    use windows::Win32::System::Wmi::{
        IWbemContext, WBEM_FLAG_FORWARD_ONLY, WBEM_GENERIC_FLAG_TYPE, WBEM_FLAG_RETURN_IMMEDIATELY,
    };
    unsafe {
        let flags = WBEM_GENERIC_FLAG_TYPE(
            WBEM_FLAG_FORWARD_ONLY.0 | WBEM_FLAG_RETURN_IMMEDIATELY.0,
        );
        let enumerator = services
            .ExecQuery(
                &windows_core::BSTR::from("WQL"),
                &windows_core::BSTR::from(query),
                flags,
                Option::<&IWbemContext>::None,
            )
            .map_err(|e| format!("WMI ExecQuery({query}): {e}"))?;
        let mut objects: [Option<windows::Win32::System::Wmi::IWbemClassObject>; 1] = [None];
        let mut returned: u32 = 0;
        let hr = enumerator.Next(-1, &mut objects, &mut returned);
        if returned == 0 {
            tracing::warn!(hr = hr.0, query, "wmi: ExecQuery Next returned no instance");
        }
        objects
            .into_iter()
            .next()
            .flatten()
            .ok_or_else(|| format!("WMI query returned no instance: {query}"))
    }
}

fn wmi_instance_string(
    instance: &windows::Win32::System::Wmi::IWbemClassObject,
    property: &str,
) -> Result<String, String> {
    let wide_name = wide(property);
    let mut variant: windows_core::VARIANT = unsafe { std::mem::zeroed() };
    unsafe {
        instance
            .Get(
                windows_core::PCWSTR(wide_name.as_ptr()),
                0,
                &mut variant,
                None,
                None,
            )
            .map_err(|e| format!("WMI Get({property}): {e}"))?;
    }
    let text = windows_core::BSTR::try_from(&variant)
        .map_err(|e| format!("WMI property {property} is not a string: {e}"))?;
    let units = unsafe { std::slice::from_raw_parts(text.as_ptr(), text.len()) };
    Ok(String::from_utf16_lossy(units))
}

fn brightness_get_wmi() -> Result<u32, String> {
    let services = wmi_services()?;
    let instance = match wmi_first_instance(&services, "SELECT CurrentBrightness FROM WmiMonitorBrightness") {
        Ok(i) => i,
        Err(first_err) => {
            // Some drivers only enumerate with SELECT *; retry before
            // giving up (the warn line above records the first attempt).
            match wmi_first_instance(&services, "SELECT * FROM WmiMonitorBrightness") {
                Ok(i) => i,
                Err(second_err) => {
                    return Err(format!("{first_err}; retry: {second_err}"));
                }
            }
        }
    };
    let wide_name = wide("CurrentBrightness");
    let mut variant: windows_core::VARIANT = unsafe { std::mem::zeroed() };
    unsafe {
        instance
            .Get(
                windows_core::PCWSTR(wide_name.as_ptr()),
                0,
                &mut variant,
                None,
                None,
            )
            .map_err(|e| format!("WMI Get(CurrentBrightness): {e}"))?;
    }
    // VariantToUInt32 coerces VT_UI1 (CIM_UINT8) cleanly.
    u32::try_from(&variant).map_err(|e| format!("brightness value not readable: {e}"))
}

fn brightness_set_wmi(level: u32) -> Result<(), String> {
    use windows::Win32::System::Wmi::{
        IWbemContext, WBEM_GENERIC_FLAG_TYPE, CIM_UINT8, CIM_UINT32,
    };
    let level = level.min(100) as u8;
    let services = wmi_services()?;
    // Instance name of the (single) monitor-methods object.
    let methods_instance = wmi_first_instance(
        &services,
        "SELECT InstanceName FROM WmiMonitorBrightnessMethods",
    )?;
    let instance_name = wmi_instance_string(&methods_instance, "InstanceName")?;
    // In-parameter instance from the class method signature.
    let mut class_obj: Option<windows::Win32::System::Wmi::IWbemClassObject> = None;
    unsafe {
        services
            .GetObject(
                &windows_core::BSTR::from("WmiMonitorBrightnessMethods"),
                WBEM_GENERIC_FLAG_TYPE(0),
                Option::<&IWbemContext>::None,
                Some(&mut class_obj),
                None,
            )
            .map_err(|e| format!("WMI GetObject(WmiMonitorBrightnessMethods): {e}"))?;
    }
    let class_obj = class_obj.ok_or_else(|| "WMI GetObject returned no class".to_string())?;
    let mut in_sig: Option<windows::Win32::System::Wmi::IWbemClassObject> = None;
    let mut out_sig: Option<windows::Win32::System::Wmi::IWbemClassObject> = None;
    unsafe {
        class_obj
            .GetMethod(
                windows_core::w!("WmiSetBrightness"),
                0,
                &mut in_sig,
                &mut out_sig,
            )
            .map_err(|e| format!("WMI GetMethod(WmiSetBrightness): {e}"))?;
    }
    let in_sig = in_sig.ok_or_else(|| "WMI method has no in-signature".to_string())?;
    let params = unsafe { in_sig.SpawnInstance(0) }
        .map_err(|e| format!("WMI SpawnInstance(WmiSetBrightness): {e}"))?;
    // Log the declared CIMTYPE of each in-parameter (spawned props are
    // null; Get reports the class-declared type). This settles any
    // variant-type mismatch at Put time with evidence, not guesses.
    for prop in ["Timeout", "Brightness"] {
        let wide_name = wide(prop);
        let mut declared: i32 = 0;
        let mut current: windows_core::VARIANT = unsafe { std::mem::zeroed() };
        match unsafe {
            params.Get(
                windows_core::PCWSTR(wide_name.as_ptr()),
                0,
                &mut current,
                Some(&mut declared),
                None,
            )
        } {
            Ok(()) => tracing::info!(prop, cimtype = declared, "wmi: declared set param type"),
            Err(e) => tracing::warn!(
                prop,
                code = e.code().0,
                "wmi: declared set param type read failed"
            ),
        }
    }
    // VT_I4 for Timeout: the documented WmiSetBrightness sample uses
    // VT_I4 for this CIM_UINT32 method parameter; VT_UI4 Put returns
    // 0x80041005 (type mismatch) with this provider.
    let timeout = windows_core::VARIANT::from(1i32);
    let brightness = windows_core::VARIANT::from(level);
    unsafe {
        params
            .Put(
                windows_core::w!("Timeout"),
                0,
                &timeout as *const windows_core::VARIANT,
                CIM_UINT32.0,
            )
            .map_err(|e| format!("WMI Put(Timeout): {e}"))?;
        params
            .Put(
                windows_core::w!("Brightness"),
                0,
                &brightness as *const windows_core::VARIANT,
                CIM_UINT8.0,
            )
            .map_err(|e| format!("WMI Put(Brightness): {e}"))?;
    }
    // ExecMethod target: the instance's own __RELPATH is canonical.
    // Hand-building ClassName.InstanceName='...' failed with
    // 0x80041002 (instance name not recognized) on this provider —
    // InstanceName backslashes/quoting don't survive path parsing.
    // Fall back to the constructed path only if __RELPATH is absent.
    let path = match wmi_instance_string(&methods_instance, "__RELPATH") {
        Ok(relpath) => {
            tracing::info!(path = %relpath, "wmi: ExecMethod target from __RELPATH");
            relpath
        }
        Err(e) => {
            tracing::warn!(error = %e, "wmi: __RELPATH read failed, using constructed path");
            let escaped = instance_name.replace('\\', "\\\\").replace('\'', "\\'");
            format!("WmiMonitorBrightnessMethods.InstanceName='{escaped}'")
        }
    };
    unsafe {
        services
            .ExecMethod(
                &windows_core::BSTR::from(&path),
                &windows_core::BSTR::from("WmiSetBrightness"),
                WBEM_GENERIC_FLAG_TYPE(0),
                Option::<&IWbemContext>::None,
                &params,
                None,
                None,
            )
            .map_err(|e| format!("WMI ExecMethod(WmiSetBrightness): {e}"))
    }
}

fn brightness_get() -> Result<u32, String> {
    match brightness_get_wmi() {
        Ok(v) => Ok(v),
        Err(wmi_err) => {
            // Fallback for non-sandbox or odd WMI setups; in the sandbox
            // this spawn is rejected by the 1-process job limit.
            match run_powershell(
                "(Get-CimInstance -Namespace root/WMI -ClassName WmiMonitorBrightness).CurrentBrightness",
            ) {
                Ok(text) => text
                    .parse::<u32>()
                    .map_err(|_| format!("wmi: {wmi_err}; powershell value '{text}' unparsable")),
                Err(ps_err) => Err(format!("wmi: {wmi_err}; powershell: {ps_err}")),
            }
        }
    }
}

fn brightness_set(level: u32) -> Result<(), String> {
    let level = level.min(100);
    match brightness_set_wmi(level) {
        Ok(()) => Ok(()),
        Err(wmi_err) => match run_powershell(&format!(
            "Invoke-CimMethod -Namespace root/WMI -ClassName WmiMonitorBrightnessMethods -MethodName WmiSetBrightness -Arguments @{{Timeout=1;Brightness={level}}}"
        )) {
            Ok(_) => Ok(()),
            Err(ps_err) => Err(format!("wmi: {wmi_err}; powershell: {ps_err}")),
        },
    }
}

unsafe extern "system" fn enum_window_entry_proc(
    hwnd: windows::Win32::Foundation::HWND,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::BOOL {
    use windows::Win32::Foundation::BOOL;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowTextLengthW, GetWindowTextW, IsWindowVisible,
    };
    unsafe {
        let list = &mut *(lparam.0 as *mut Vec<(usize, String)>);
        if list.len() >= 128 {
            return BOOL(0);
        }
        if IsWindowVisible(hwnd).as_bool() {
            let len = GetWindowTextLengthW(hwnd);
            if len > 0 {
                let mut buffer = vec![0u16; len as usize + 1];
                let copied = GetWindowTextW(hwnd, &mut buffer);
                if copied > 0 {
                    let title = String::from_utf16_lossy(&buffer[..copied.min(len) as usize]);
                    if !title.trim().is_empty() {
                        list.push((hwnd.0 as usize, title));
                    }
                }
            }
        }
    }
    BOOL(1)
}

fn list_window_entries() -> Vec<(usize, String)> {
    use windows::Win32::Foundation::LPARAM;
    use windows::Win32::UI::WindowsAndMessaging::EnumWindows;
    let mut list: Vec<(usize, String)> = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(enum_window_entry_proc),
            LPARAM(&mut list as *mut Vec<(usize, String)> as isize),
        );
    }
    list
}

fn focus_window_title(title: &str) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow,
    };
    let entries = list_window_entries();
    let Some((ptr, _)) = entries.iter().find(|(_, t)| t == title) else {
        return false;
    };
    let hwnd = HWND(*ptr as *mut core::ffi::c_void);
    unsafe {
        // Foreground-steal rules reject a bare SetForegroundWindow from a
        // background process. The classic workaround attaches to the
        // FOREGROUND window's thread (not the target's): while attached,
        // the input queues merge and the call inherits foreground
        // privileges. (Attaching to the target thread — the previous
        // version — does nothing when the target is our own window.)
        let current = GetCurrentThreadId();
        let foreground = GetForegroundWindow();
        let fg_thread = if foreground.0.is_null() {
            0
        } else {
            GetWindowThreadProcessId(foreground, None)
        };
        let attached = fg_thread != 0
            && fg_thread != current
            && AttachThreadInput(current, fg_thread, true).as_bool();
        let _ = BringWindowToTop(hwnd);
        let ok = SetForegroundWindow(hwnd).as_bool();
        let last_err = std::io::Error::last_os_error();
        let fg_after = GetForegroundWindow();
        if attached {
            let _ = AttachThreadInput(current, fg_thread, false);
        }
        let result = ok || fg_after == hwnd;
        tracing::info!(attached, result, current, fg_thread, ok, foreground = foreground.0 as usize, fg_after = fg_after.0 as usize, last_error = %last_err, "focusWindow attempt");
        result
    }
}

fn close_app_window_title(title: &str) -> bool {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
    match list_window_entries().iter().find(|(_, t)| t == title) {
        Some((ptr, _)) => unsafe {
            PostMessageW(HWND(*ptr as *mut core::ffi::c_void), WM_CLOSE, WPARAM(0), LPARAM(0))
                .is_ok()
        },
        None => false,
    }
}

fn kill_process_name(exe_name: &str) -> bool {
    use windows::Win32::Foundation::{CloseHandle, BOOL};
    use windows::Win32::System::Threading::{
        OpenProcess, TerminateProcess, PROCESS_ACCESS_RIGHTS,
    };
    let Ok(entries) = process_entries() else {
        return false;
    };
    let mut any = false;
    for (pid, name) in entries.iter().filter(|(_, n)| n == exe_name) {
        unsafe {
            // PROCESS_TERMINATE = 1
            if let Ok(handle) = OpenProcess(PROCESS_ACCESS_RIGHTS(1), BOOL(0), *pid) {
                let _ = TerminateProcess(handle, 1);
                let _ = CloseHandle(handle);
                any = true;
            }
        }
    }
    any
}

fn clipboard_formats() -> Vec<String> {
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EnumClipboardFormats, GetClipboardFormatNameW, OpenClipboard,
    };
    unsafe {
        if OpenClipboard(None).is_err() {
            return Vec::new();
        }
        let mut out: Vec<String> = Vec::new();
        let mut format: u32 = 0;
        loop {
            format = EnumClipboardFormats(format);
            if format == 0 || out.len() >= 64 {
                break;
            }
            // Standard clipboard format ids (CF_*); registered formats
            // carry their own names.
            let label = match format {
                1 => "CF_TEXT",
                2 => "CF_BITMAP",
                8 => "CF_DIB",
                13 => "CF_UNICODETEXT",
                14 => "CF_OEMTEXT",
                15 => "CF_HDROP",
                16 => "CF_LOCALE",
                17 => "CF_DIBV5",
                _ => "",
            };
            if !label.is_empty() {
                out.push(label.to_string());
            } else {
                let mut buf = vec![0u16; 256];
                let copied = GetClipboardFormatNameW(format, &mut buf);
                if copied > 0 {
                    out.push(String::from_utf16_lossy(&buf[..copied as usize]));
                } else {
                    out.push(format!("CF_FORMAT_{format}"));
                }
            }
        }
        let _ = CloseClipboard();
        out
    }
}

fn clipboard_files() -> Vec<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, OpenClipboard,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    // CF_HDROP = 15
    unsafe {
        if OpenClipboard(None).is_err() {
            return Vec::new();
        }
        let files = (|| -> Vec<String> {
            let Ok(handle) = GetClipboardData(15) else {
                return Vec::new();
            };
            let ptr = GlobalLock(HGLOBAL(handle.0));
            if ptr.is_null() {
                return Vec::new();
            }
            let hdrop = HDROP(ptr);
            let count = DragQueryFileW(hdrop, u32::MAX, None);
            let mut out = Vec::new();
            for i in 0..count.min(256) {
                let mut buf = vec![0u16; 1024];
                let copied = DragQueryFileW(hdrop, i, Some(&mut buf));
                if copied > 0 {
                    out.push(String::from_utf16_lossy(&buf[..copied as usize]));
                }
            }
            let _ = GlobalUnlock(HGLOBAL(handle.0));
            out
        })();
        let _ = CloseClipboard();
        files
    }
}

fn printers_list() -> Result<Vec<String>, String> {
    use windows::Win32::Graphics::Printing::{EnumPrintersW, PRINTER_INFO_2W};
    use windows_core::PCWSTR;
    unsafe {
        // PRINTER_ENUM_LOCAL = 2, level 2 = PRINTER_INFO_2W.
        let mut needed: u32 = 0;
        let mut returned: u32 = 0;
        let first = EnumPrintersW(2, PCWSTR::null(), 2, None, &mut needed, &mut returned);
        if needed == 0 {
            return first.map(|_| Vec::new()).map_err(|e| e.to_string());
        }
        let mut buf = vec![0u8; needed as usize];
        EnumPrintersW(2, PCWSTR::null(), 2, Some(&mut buf), &mut needed, &mut returned)
            .map_err(|e| e.to_string())?;
        let infos =
            std::slice::from_raw_parts(buf.as_ptr() as *const PRINTER_INFO_2W, returned as usize);
        Ok(infos
            .iter()
            .take(64)
            .map(|p| wide_ptr_string(p.pPrinterName.0 as *const u16))
            .collect())
    }
}

fn bluetooth_list() -> Result<Vec<String>, String> {
    use windows::Win32::Devices::Bluetooth::{
        BluetoothFindDeviceClose, BluetoothFindFirstDevice, BluetoothFindNextDevice,
        BLUETOOTH_DEVICE_INFO, BLUETOOTH_DEVICE_SEARCH_PARAMS,
    };
    use windows::Win32::Foundation::BOOL;
    unsafe {
        let mut params = BLUETOOTH_DEVICE_SEARCH_PARAMS::default();
        params.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32;
        params.fReturnAuthenticated = BOOL(1);
        params.fReturnRemembered = BOOL(1);
        params.fReturnUnknown = BOOL(1);
        params.fReturnConnected = BOOL(1);
        params.fIssueInquiry = BOOL(1);
        params.cTimeoutMultiplier = 4;
        let mut info = BLUETOOTH_DEVICE_INFO::default();
        info.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32;
        let find = BluetoothFindFirstDevice(&params, &mut info).map_err(|e| e.to_string())?;
        let mut out = vec![wide_slice_string(&info.szName)];
        loop {
            if out.len() >= 32 {
                break;
            }
            let mut next = BLUETOOTH_DEVICE_INFO::default();
            next.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32;
            if BluetoothFindNextDevice(find, &mut next).is_err() {
                break;
            }
            out.push(wide_slice_string(&next.szName));
        }
        let _ = BluetoothFindDeviceClose(find);
        Ok(out)
    }
}

/// Poll a WinRT async operation to completion (5s cap), then GetResults.
/// (In windows 0.58, IAsyncOperation lives in windows::Foundation, not windows_core.)
fn block_on_op<T>(op: windows::Foundation::IAsyncOperation<T>) -> Result<T, String>
where
    T: windows_core::RuntimeType + 'static,
{
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let status = op.Status().map_err(|e| e.to_string())?;
        match status.0 {
            1 => break, // Completed
            2 => return Err("async operation cancelled".to_string()),
            3 => return Err("async operation failed".to_string()),
            _ => {
                if std::time::Instant::now() > deadline {
                    return Err("timed out waiting for Windows async operation".to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
    op.GetResults().map_err(|e| e.to_string())
}

/// (available, playing, status name, title, artist) for the current
/// system media session (SMTC). Any failure degrades to unavailable.
fn smtc_state() -> (bool, bool, String, String, String) {
    use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    let unavailable = (false, false, String::new(), String::new(), String::new());
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let op = match GlobalSystemMediaTransportControlsSessionManager::RequestAsync() {
        Ok(o) => o,
        Err(_) => return unavailable,
    };
    let manager = match block_on_op(op) {
        Ok(m) => m,
        Err(_) => return unavailable,
    };
    let session = match manager.GetCurrentSession() {
        Ok(s) => s,
        Err(_) => return unavailable,
    };
    let status_name = match session.GetPlaybackInfo() {
        Ok(info) => match info.PlaybackStatus() {
            Ok(s) => match s.0 {
                4 => "Playing",
                5 => "Paused",
                3 => "Stopped",
                2 => "Changing",
                1 => "Opened",
                _ => "Closed",
            }
            .to_string(),
            Err(_) => "Unknown".to_string(),
        },
        Err(_) => "Unknown".to_string(),
    };
    let (title, artist) = match session.TryGetMediaPropertiesAsync() {
        Ok(pop) => match block_on_op(pop) {
            Ok(props) => (
                props.Title().map(|h| h.to_string_lossy()).unwrap_or_default(),
                props.Artist().map(|h| h.to_string_lossy()).unwrap_or_default(),
            ),
            Err(_) => (String::new(), String::new()),
        },
        Err(_) => (String::new(), String::new()),
    };
    let playing = status_name == "Playing";
    (true, playing, status_name, title, artist)
}

/// Show a WinRT toast attributed to the "FluidOS" app id (registered in
/// HKCU on first use). Best-effort: false means the toast did not show.
fn toast_show(title: &str, body: &str) -> bool {
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    use windows_core::HSTRING;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let _ = registry_write_string(
        "HKCU",
        r"Software\Classes\AppUserModelId\FluidOS",
        "DisplayName",
        "FluidOS",
    );
    let _ = registry_write_dword(
        "HKCU",
        r"Software\Classes\AppUserModelId\FluidOS",
        "ShowInSettings",
        1,
    );
    let xml = format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
        xml_escape(title),
        xml_escape(body)
    );
    let doc = match XmlDocument::new() {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(error = %e, "toast: XmlDocument::new failed");
            return false;
        }
    };
    if let Err(e) = doc.LoadXml(&HSTRING::from(xml)) {
        tracing::warn!(error = %e, "toast: LoadXml failed");
        return false;
    }
    let toast = match ToastNotification::CreateToastNotification(&doc) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "toast: CreateToastNotification failed");
            return false;
        }
    };
    // Unpackaged processes have no package identity, so the WithId
    // factory rejects them (0x80073D54). The supported desktop path is
    // an explicit process AUMID (registered in HKCU by the supervisor)
    // plus a notifier created from the current process identity.
    match unsafe { windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(windows_core::w!("FluidOS")) } {
        Ok(()) => tracing::info!("toast: explicit AUMID set ok"),
        Err(e) => tracing::warn!(code = e.code().0, "toast: SetCurrentProcessExplicitAppUserModelID failed"),
    }
    let notifier = match ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from("FluidOS")) {
        Ok(n) => n,
        Err(e1) => {
            tracing::info!(error = %e1, "toast: CreateToastNotifierWithId failed, trying CreateToastNotifier");
            match ToastNotificationManager::CreateToastNotifier() {
                Ok(n) => n,
                Err(e) => {
                    tracing::warn!(error = %e, "toast: CreateToastNotifier failed");
                    return false;
                }
            }
        }
    };
    match notifier.Show(&toast) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(error = %e, "toast: Show failed");
            false
        }
    }
}

/// Watch a folder with ReadDirectoryChangesW; events queue into
/// state.file_events as "added:name" / "removed:name" / "modified:name" /
/// "renamed-from:name" / "renamed-to:name" and drain on the JS tick.
fn spawn_file_watcher(state: Arc<ScriptState>, folder: PathBuf) {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE, OPEN_EXISTING,
    };
    use windows_core::PCWSTR;
    let folder_wide = wide(&folder.to_string_lossy());
    let handle = unsafe {
        CreateFileW(
            PCWSTR(folder_wide.as_ptr()),
            1, // FILE_LIST_DIRECTORY
            FILE_SHARE_MODE(0x0000_0002 | 0x0000_0004 | 0x0000_0008), // READ|WRITE|DELETE
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0x0200_0000), // FILE_FLAG_BACKUP_SEMANTICS
            HANDLE(std::ptr::null_mut()),
        )
    };
    let handle = match handle {
        Ok(handle) => handle,
        Err(e) => {
            // Display without the \\?\ verbatim prefix (canonicalized
            // paths read as noise); include the OS error, which the
            // old warning discarded.
            let shown = folder.display().to_string();
            let shown = shown.strip_prefix(r"\\?\").unwrap_or(&shown).to_string();
            tracing::warn!(target: "js", "watchFolder: cannot open folder {shown} ({e})");
            return;
        }
    };
    let handle_usize = handle.0 as usize;
    state
        .watch_handles
        .lock()
        .unwrap()
        .push(handle_usize);
    let events = state.file_events.clone();
    std::thread::spawn(move || {
        use windows::Win32::Foundation::{BOOL, HANDLE};
        use windows::Win32::Storage::FileSystem::{ReadDirectoryChangesW, FILE_NOTIFY_CHANGE};
        let dir_handle = HANDLE(handle_usize as *mut core::ffi::c_void);
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let mut bytes: u32 = 0;
            // FILE_NAME | DIR_NAME | LAST_WRITE = 0x01 | 0x02 | 0x10
            let filter = FILE_NOTIFY_CHANGE(0x0000_0013);
            let ok = unsafe {
                ReadDirectoryChangesW(
                    dir_handle,
                    buffer.as_mut_ptr() as *mut core::ffi::c_void,
                    buffer.len() as u32,
                    BOOL(0),
                    filter,
                    Some(&mut bytes),
                    None,
                    None,
                )
            };
            if ok.is_err() || bytes == 0 {
                break;
            }
            let total = bytes as usize;
            let mut offset = 0usize;
            while offset + 12 <= total {
                let next = u32::from_le_bytes(buffer[offset..offset + 4].try_into().unwrap());
                let action = u32::from_le_bytes(buffer[offset + 4..offset + 8].try_into().unwrap());
                let name_len =
                    u32::from_le_bytes(buffer[offset + 8..offset + 12].try_into().unwrap()) as usize;
                let name_end = (offset + 12 + name_len).min(total);
                let units: Vec<u16> = buffer[offset + 12..name_end]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let action_name = match action {
                    1 => "added",
                    2 => "removed",
                    3 => "modified",
                    4 => "renamed-from",
                    5 => "renamed-to",
                    _ => "changed",
                };
                events
                    .lock()
                    .unwrap()
                    .push(format!("{action_name}:{}", String::from_utf16_lossy(&units)));
                if next == 0 {
                    break;
                }
                offset += next as usize;
            }
        }
    });
}

/// Parse a hotkey spec ("Control+Shift+K", "F5") into (modifiers, vk).
/// Modifier bits: MOD_ALT=1, MOD_CONTROL=2, MOD_SHIFT=4, MOD_WIN=8.
fn parse_hotkey(mods: &str, key: &str) -> Result<(u32, u32), String> {
    let mut modifiers: u32 = 0;
    for part in mods.split('+') {
        match part.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers |= 2,
            "alt" => modifiers |= 1,
            "shift" => modifiers |= 4,
            "win" | "windows" | "meta" => modifiers |= 8,
            "" => {}
            other => return Err(format!("unknown hotkey modifier '{other}'")),
        }
    }
    let k = key.trim();
    let vk: u32 = if k.len() == 1 {
        let c = k.chars().next().unwrap();
        if c.is_ascii_alphanumeric() {
            c.to_ascii_uppercase() as u32
        } else {
            return Err(format!("unsupported hotkey key '{key}'"));
        }
    } else {
        let lower = k.to_ascii_lowercase();
        match lower.as_str() {
            "space" => 0x20,
            "enter" | "return" => 0x0D,
            "escape" | "esc" => 0x1B,
            "tab" => 0x09,
            "backspace" => 0x08,
            "delete" | "del" => 0x2E,
            "insert" => 0x2D,
            "home" => 0x24,
            "end" => 0x23,
            "pageup" => 0x21,
            "pagedown" => 0x22,
            "arrowup" => 0x26,
            "arrowdown" => 0x28,
            "arrowleft" => 0x25,
            "arrowright" => 0x27,
            _ => {
                let vk = lower
                    .strip_prefix('f')
                    .and_then(|n| n.parse::<u32>().ok())
                    .filter(|n| (1..=12).contains(n))
                    .map(|n| 0x70 + n - 1);
                match vk {
                    Some(v) => v,
                    None => return Err(format!("unsupported hotkey key '{key}'")),
                }
            }
        }
    };
    Ok((modifiers, vk))
}

fn make_system_object<'js>(
    ctx: Ctx<'js>,
    state: &Arc<ScriptState>,
) -> Result<Object<'js>, Error> {
    let obj = Object::new(ctx.clone())?;

    let battery_state = state.clone();
    obj.set(
        "battery",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>, Error> {
            require_permission(&ctx, &battery_state, "battery")?;
            use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
            let mut status = SYSTEM_POWER_STATUS {
                ACLineStatus: 0,
                BatteryFlag: 0,
                BatteryLifePercent: 0,
                SystemStatusFlag: 0,
                BatteryLifeTime: 0,
                BatteryFullLifeTime: 0,
            };
            unsafe {
                GetSystemPowerStatus(&mut status)
                    .map_err(|e| js_err(&ctx, &format!("battery failed: {e}")))?;
            }
            let info = Object::new(ctx.clone())?;
            if status.BatteryLifePercent == 255 {
                info.set("percent", Value::new_null(ctx.clone()))?;
            } else {
                info.set("percent", status.BatteryLifePercent)?;
            }
            info.set("charging", status.BatteryFlag & 8 != 0)?;
            info.set("acOnline", status.ACLineStatus == 1)?;
            info.set("saver", status.SystemStatusFlag & 1 != 0)?;
            info.into_js(&ctx)
        })?,
    )?;

    let volume_state = state.clone();
    obj.set(
        "volume",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<f32, Error> {
            require_permission(&ctx, &volume_state, "volume")?;
            let endpoint =
                audio_endpoint_volume().map_err(|m| js_err(&ctx, &format!("volume failed: {m}")))?;
            unsafe { endpoint.GetMasterVolumeLevelScalar() }
                .map_err(|e| js_err(&ctx, &format!("volume failed: {e}")))
        })?,
    )?;

    let set_volume_state = state.clone();
    obj.set(
        "setVolume",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, level: f32| -> Result<(), Error> {
            require_permission(&ctx, &set_volume_state, "volume")?;
            let endpoint = audio_endpoint_volume()
                .map_err(|m| js_err(&ctx, &format!("setVolume failed: {m}")))?;
            unsafe { endpoint.SetMasterVolumeLevelScalar(level.clamp(0.0, 1.0), std::ptr::null()) }
                .map_err(|e| js_err(&ctx, &format!("setVolume failed: {e}")))
        })?,
    )?;

    let volume_up_state = state.clone();
    obj.set(
        "volumeUp",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<(), Error> {
            require_permission(&ctx, &volume_up_state, "volume")?;
            send_virtual_key(windows::Win32::UI::Input::KeyboardAndMouse::VK_VOLUME_UP);
            Ok(())
        })?,
    )?;
    let volume_down_state = state.clone();
    obj.set(
        "volumeDown",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<(), Error> {
            require_permission(&ctx, &volume_down_state, "volume")?;
            send_virtual_key(windows::Win32::UI::Input::KeyboardAndMouse::VK_VOLUME_DOWN);
            Ok(())
        })?,
    )?;
    let mute_state = state.clone();
    obj.set(
        "mute",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<(), Error> {
            require_permission(&ctx, &mute_state, "volume")?;
            send_virtual_key(windows::Win32::UI::Input::KeyboardAndMouse::VK_VOLUME_MUTE);
            Ok(())
        })?,
    )?;

    let media_state = state.clone();
    let media_keys: [(&str, windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY); 4] = [
        ("mediaPlayPause", windows::Win32::UI::Input::KeyboardAndMouse::VK_MEDIA_PLAY_PAUSE),
        ("mediaNext", windows::Win32::UI::Input::KeyboardAndMouse::VK_MEDIA_NEXT_TRACK),
        ("mediaPrevious", windows::Win32::UI::Input::KeyboardAndMouse::VK_MEDIA_PREV_TRACK),
        ("mediaStop", windows::Win32::UI::Input::KeyboardAndMouse::VK_MEDIA_STOP),
    ];
    for (name, vk) in media_keys {
        let media_capability_state = media_state.clone();
        obj.set(
            name,
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<(), Error> {
                require_permission(&ctx, &media_capability_state, "media")?;
                send_virtual_key(vk);
                Ok(())
            })?,
        )?;
    }

    let clipboard_state = state.clone();
    obj.set(
        "clipboardGet",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>, Error> {
            require_permission(&ctx, &clipboard_state, "clipboard")?;
            use windows::Win32::Foundation::HGLOBAL;
            use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
            use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
            // CF_UNICODETEXT = 13 (no typed const exists in windows 0.58).
            const CF_UNICODETEXT: u32 = 13;
            unsafe {
                let opened = OpenClipboard(None);
                if opened.is_err() {
                    return Err(js_err(&ctx, "clipboardGet failed: cannot open clipboard"));
                }
                let read = (|| -> Result<Option<String>, String> {
                    let handle = GetClipboardData(CF_UNICODETEXT).map_err(|e| e.to_string())?;
                    let ptr = GlobalLock(HGLOBAL(handle.0)) as *const u16;
                    if ptr.is_null() {
                        return Err("GlobalLock failed".to_string());
                    }
                    let mut units: Vec<u16> = Vec::new();
                    for i in 0..1_048_576 {
                        let unit = *ptr.add(i);
                        if unit == 0 {
                            break;
                        }
                        units.push(unit);
                    }
                    let _ = GlobalUnlock(HGLOBAL(handle.0));
                    Ok(Some(String::from_utf16_lossy(&units)))
                })();
                let _ = CloseClipboard();
                match read {
                    Ok(Some(text)) => text.into_js(&ctx),
                    _ => Ok(Value::new_null(ctx)),
                }
            }
        })?,
    )?;

    let clipboard_set_state = state.clone();
    obj.set(
        "clipboardSet",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, text: String| -> Result<bool, Error> {
            require_permission(&ctx, &clipboard_set_state, "clipboard")?;
            audit_call(&clipboard_set_state, "clipboardSet");
            use windows::Win32::Foundation::HANDLE;
            use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
            use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
            // CF_UNICODETEXT = 13 (no typed const exists in windows 0.58).
            const CF_UNICODETEXT: u32 = 13;
            unsafe {
                OpenClipboard(None).map_err(|e| js_err(&ctx, &format!("clipboardSet failed: {e}")))?;
                let outcome: Result<bool, String> = (|| {
                    EmptyClipboard().map_err(|e| e.to_string())?;
                    let units = wide(&text);
                    let handle = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2).map_err(|e| e.to_string())?;
                    let ptr = GlobalLock(handle) as *mut u16;
                    if ptr.is_null() {
                        return Err("GlobalLock failed".to_string());
                    }
                    std::ptr::copy_nonoverlapping(units.as_ptr(), ptr, units.len());
                    let _ = GlobalUnlock(handle);
                    SetClipboardData(CF_UNICODETEXT, HANDLE(handle.0)).map_err(|e| e.to_string())?;
                    Ok(true)
                })();
                let _ = CloseClipboard();
                outcome.map_err(|m| js_err(&ctx, &format!("clipboardSet failed: {m}")))
            }
        })?,
    )?;

    let stats_state = state.clone();
    obj.set(
        "cpu",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<f32, Error> {
            require_permission(&ctx, &stats_state, "stats")?;
            Ok(cpu_percent())
        })?,
    )?;

    let memory_state = state.clone();
    obj.set(
        "memory",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>, Error> {
            require_permission(&ctx, &memory_state, "stats")?;
            use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
            let mut status: MEMORYSTATUSEX = unsafe { core::mem::zeroed() };
            status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            unsafe {
                GlobalMemoryStatusEx(&mut status)
                    .map_err(|e| js_err(&ctx, &format!("memory failed: {e}")))?;
            }
            let info = Object::new(ctx.clone())?;
            info.set("totalMB", (status.ullTotalPhys / 1_048_576) as u32)?;
            info.set("availableMB", (status.ullAvailPhys / 1_048_576) as u32)?;
            info.set("loadPercent", status.dwMemoryLoad)?;
            info.into_js(&ctx)
        })?,
    )?;

    let disk_state = state.clone();
    obj.set(
        "disk",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, path: Opt<String>| -> Result<Value<'js>, Error> {
                require_permission(&ctx, &disk_state, "stats")?;
                use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
                use windows_core::PCWSTR;
                let target = path.0.unwrap_or_else(|| "C:\\".to_string());
                let target_wide = wide(&target);
                let (mut free, mut total) = (0u64, 0u64);
                unsafe {
                    GetDiskFreeSpaceExW(
                        PCWSTR(target_wide.as_ptr()),
                        Some(&mut free),
                        Some(&mut total),
                        None,
                    )
                    .map_err(|e| js_err(&ctx, &format!("disk failed: {e}")))?;
                }
                let info = Object::new(ctx.clone())?;
                info.set("freeMB", (free / 1_048_576) as u32)?;
                info.set("totalMB", (total / 1_048_576) as u32)?;
                info.into_js(&ctx)
            },
        )?,
    )?;

    let notify_state = state.clone();
    obj.set(
        "notify",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, title: String, body: String| -> Result<bool, Error> {
                require_permission(&ctx, &notify_state, "notify")?;
                let hwnd = notify_state
                    .last_window
                    .lock()
                    .unwrap()
                    .and_then(engine_win::hwnd_of)
                    .unwrap_or(0);
                Ok(notify_balloon(hwnd, &title, &body))
            },
        )?,
    )?;

    let screenshot_state = state.clone();
    obj.set(
        "screenshot",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, path: Opt<String>| -> Result<String, Error> {
                require_permission(&ctx, &screenshot_state, "screenshot")?;
                audit_call(&screenshot_state, "screenshot");
                let target = match path.0 {
                    Some(p) => resolve_asset(&screenshot_state, &p),
                    None => screenshot_state.base_dir.join("screenshot.bmp"),
                };
                screenshot_bmp(&target)
                    .map_err(|m| js_err(&ctx, &format!("screenshot failed: {m}")))?;
                Ok(target.to_string_lossy().into_owned())
            },
        )?,
    )?;

    let shell_state = state.clone();
    obj.set(
        "openUrl",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, url: String| -> Result<bool, Error> {
            require_permission(&ctx, &shell_state, "shell")?;
            let url = url.trim();
            if url.is_empty() {
                return Err(js_err(&ctx, "openUrl: url must not be empty"));
            }
            audit_call(&shell_state, "openUrl");
            use windows::Win32::UI::Shell::ShellExecuteW;
            use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
            use windows_core::PCWSTR;
            let url_wide = wide(&url);
            let result = unsafe {
                ShellExecuteW(
                    None,
                    PCWSTR::null(),
                    PCWSTR(url_wide.as_ptr()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            Ok(result.0 as isize > 32)
        })?,
    )?;

    let open_path_state = state.clone();
    obj.set(
        "openPath",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, path: String| -> Result<bool, Error> {
            require_permission(&ctx, &open_path_state, "shell")?;
            let path = path.trim();
            if path.is_empty() {
                return Err(js_err(&ctx, "openPath: path must not be empty"));
            }
            audit_call(&open_path_state, "openPath");
            use windows::Win32::UI::Shell::ShellExecuteW;
            use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
            use windows_core::PCWSTR;
            let path_wide = wide(&path);
            let result = unsafe {
                ShellExecuteW(
                    None,
                    windows_core::w!("open"),
                    PCWSTR(path_wide.as_ptr()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            Ok(result.0 as isize > 32)
        })?,
    )?;

    let open_app_state = state.clone();
    obj.set(
        "openApp",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, target: String, args: Opt<String>| -> Result<bool, Error> {
                require_permission(&ctx, &open_app_state, "shell")?;
                let target = target.trim().trim_matches('"');
                if target.is_empty() {
                    return Err(js_err(&ctx, "openApp: target must not be empty"));
                }
                audit_call(&open_app_state, "openApp");
                let resolved = if target.contains('\\') || target.contains('/') {
                    target.to_string()
                } else {
                    find_executable(target).unwrap_or_else(|| target.to_string())
                };
                let params = args.0.filter(|s| !s.trim().is_empty());
                Ok(shell_execute(Some("open"), &resolved, params.as_deref()))
            },
        )?,
    )?;

    let open_with_state = state.clone();
    obj.set(
        "openWith",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, app: String, file: String| -> Result<bool, Error> {
                require_permission(&ctx, &open_with_state, "shell")?;
                let app = app.trim().trim_matches('"');
                let file = file.trim().trim_matches('"');
                if app.is_empty() || file.is_empty() {
                    return Err(js_err(&ctx, "openWith: app and file must not be empty"));
                }
                audit_call(&open_with_state, "openWith");
                let resolved = if app.contains('\\') || app.contains('/') {
                    app.to_string()
                } else {
                    find_executable(app).unwrap_or_else(|| app.to_string())
                };
                Ok(shell_execute(Some("open"), &resolved, Some(&quote_arg(file))))
            },
        )?,
    )?;

    let find_app_state = state.clone();
    obj.set(
        "findApp",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, name: String| -> Result<Value<'js>, Error> {
                require_permission(&ctx, &find_app_state, "shell")?;
                match find_executable(&name) {
                    Some(path) => Ok(path.into_js(&ctx)?),
                    None => Ok(Value::new_null(ctx.clone())),
                }
            },
        )?,
    )?;

    let list_apps_state = state.clone();
    obj.set(
        "listInstalledApps",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>, Error> {
            require_permission(&ctx, &list_apps_state, "shell")?;
            let apps = installed_apps();
            let out = rquickjs::Array::new(ctx.clone())?;
            for (i, app) in apps.into_iter().enumerate() {
                let item = Object::new(ctx.clone())?;
                item.set("name", app.name)?;
                item.set("location", app.location)?;
                item.set("icon", app.icon)?;
                out.set(i, item)?;
            }
            out.into_js(&ctx)
        })?,
    )?;

    // --- stats extras (same "stats" toggle) ---
    let uptime_state = state.clone();
    obj.set(
        "uptimeSeconds",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<u64, Error> {
            require_permission(&ctx, &uptime_state, "stats")?;
            use windows::Win32::System::SystemInformation::GetTickCount64;
            Ok(unsafe { GetTickCount64() } / 1000)
        })?,
    )?;

    let cpu_count_state = state.clone();
    obj.set(
        "cpuCount",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<u32, Error> {
            require_permission(&ctx, &cpu_count_state, "stats")?;
            use windows::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
            let mut info = SYSTEM_INFO::default();
            unsafe {
                GetSystemInfo(&mut info);
            }
            Ok(info.dwNumberOfProcessors)
        })?,
    )?;

    let os_version_state = state.clone();
    obj.set(
        "osVersion",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<String, Error> {
            require_permission(&ctx, &os_version_state, "stats")?;
            os_version_string().map_err(|m| js_err(&ctx, &format!("osVersion failed: {m}")))
        })?,
    )?;

    let computer_name_state = state.clone();
    obj.set(
        "computerName",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<String, Error> {
            require_permission(&ctx, &computer_name_state, "stats")?;
            Ok(env_var("COMPUTERNAME").unwrap_or_else(|| "unknown".to_string()))
        })?,
    )?;

    let user_name_state = state.clone();
    obj.set(
        "userName",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<String, Error> {
            require_permission(&ctx, &user_name_state, "stats")?;
            Ok(env_var("USERNAME").unwrap_or_else(|| "unknown".to_string()))
        })?,
    )?;

    let env_state = state.clone();
    obj.set(
        "env",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, name: String| -> Result<Value<'js>, Error> {
            require_permission(&ctx, &env_state, "stats")?;
            match env_var(&name) {
                Some(v) => v.into_js(&ctx),
                None => Ok(Value::new_null(ctx)),
            }
        })?,
    )?;

    let elevated_state = state.clone();
    obj.set(
        "isElevated",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<bool, Error> {
            require_permission(&ctx, &elevated_state, "stats")?;
            is_elevated().map_err(|m| js_err(&ctx, &format!("isElevated failed: {m}")))
        })?,
    )?;

    let drives_state = state.clone();
    obj.set(
        "drives",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Vec<String>, Error> {
            require_permission(&ctx, &drives_state, "stats")?;
            Ok(drives_list())
        })?,
    )?;

    let gpu_state = state.clone();
    obj.set(
        "gpu",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>, Error> {
            require_permission(&ctx, &gpu_state, "stats")?;
            let (name, dedicated_mb) =
                gpu_info().map_err(|m| js_err(&ctx, &format!("gpu failed: {m}")))?;
            let info = Object::new(ctx.clone())?;
            info.set("name", name)?;
            info.set("dedicatedMB", dedicated_mb)?;
            info.into_js(&ctx)
        })?,
    )?;

    // --- volume extras (same "volume" toggle) ---
    let out_devices_state = state.clone();
    obj.set(
        "outputDevices",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Vec<String>, Error> {
            require_permission(&ctx, &out_devices_state, "volume")?;
            use windows::Win32::Media::Audio::eRender;
            audio_device_ids(eRender).map_err(|m| js_err(&ctx, &format!("outputDevices failed: {m}")))
        })?,
    )?;

    let in_devices_state = state.clone();
    obj.set(
        "inputDevices",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Vec<String>, Error> {
            require_permission(&ctx, &in_devices_state, "volume")?;
            use windows::Win32::Media::Audio::eCapture;
            audio_device_ids(eCapture).map_err(|m| js_err(&ctx, &format!("inputDevices failed: {m}")))
        })?,
    )?;

    let default_out_state = state.clone();
    obj.set(
        "defaultOutput",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<String, Error> {
            require_permission(&ctx, &default_out_state, "volume")?;
            default_output_id().map_err(|m| js_err(&ctx, &format!("defaultOutput failed: {m}")))
        })?,
    )?;

    // --- new toggles: network / display / windows / processes ---
    let network_state = state.clone();
    obj.set(
        "network",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>, Error> {
            require_permission(&ctx, &network_state, "network")?;
            let (ipv4, wifi, ethernet) =
                network_info().map_err(|m| js_err(&ctx, &format!("network failed: {m}")))?;
            let info = Object::new(ctx.clone())?;
            info.set("ipv4", ipv4)?;
            info.set("wifi", wifi)?;
            info.set("ethernet", ethernet)?;
            info.into_js(&ctx)
        })?,
    )?;

    let displays_state = state.clone();
    obj.set(
        "displays",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>, Error> {
            require_permission(&ctx, &displays_state, "display")?;
            let list = displays_info().map_err(|m| js_err(&ctx, &format!("displays failed: {m}")))?;
            let arr = rquickjs::Array::new(ctx.clone())?;
            for (idx, d) in list.into_iter().enumerate() {
                let o = Object::new(ctx.clone())?;
                o.set("name", d.name)?;
                o.set("primary", d.primary)?;
                o.set("x", d.x)?;
                o.set("y", d.y)?;
                o.set("width", d.width)?;
                o.set("height", d.height)?;
                o.set("dpi", d.dpi)?;
                arr.set(idx, o.into_js(&ctx)?)?;
            }
            arr.into_js(&ctx)
        })?,
    )?;

    let screen_state = state.clone();
    obj.set(
        "screen",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>, Error> {
            require_permission(&ctx, &screen_state, "display")?;
            use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
            let info = Object::new(ctx.clone())?;
            info.set("width", unsafe { GetSystemMetrics(SM_CXSCREEN) })?;
            info.set("height", unsafe { GetSystemMetrics(SM_CYSCREEN) })?;
            info.into_js(&ctx)
        })?,
    )?;

    let windows_state = state.clone();
    obj.set(
        "listWindows",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Vec<String>, Error> {
            require_permission(&ctx, &windows_state, "windows")?;
            Ok(list_window_titles())
        })?,
    )?;

    let processes_state = state.clone();
    obj.set(
        "processes",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>, Error> {
            require_permission(&ctx, &processes_state, "processes")?;
            let (count, names) =
                process_names().map_err(|m| js_err(&ctx, &format!("processes failed: {m}")))?;
            let info = Object::new(ctx.clone())?;
            info.set("count", count)?;
            info.set("names", names)?;
            info.into_js(&ctx)
        })?,
    )?;

    // --- Batch 2: files / audio / registry / wifi / brightness / control ---
    let read_file_state = state.clone();
    obj.set(
        "readFile",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, rel: String| -> Result<String, Error> {
                require_permission(&ctx, &read_file_state, "files")?;
                let path = scoped_path(&read_file_state, &rel).map_err(|m| js_err(&ctx, &m))?;
                std::fs::read_to_string(&path)
                    .map_err(|e| js_err(&ctx, &format!("readFile failed: {e}")))
            },
        )?,
    )?;

    let write_file_state = state.clone();
    obj.set(
        "writeFile",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, rel: String, text: String| -> Result<bool, Error> {
                require_permission(&ctx, &write_file_state, "files")?;
                require_write_allowed(&ctx, &write_file_state)?;
                audit_call(&write_file_state, "writeFile");
                let path = scoped_path(&write_file_state, &rel).map_err(|m| js_err(&ctx, &m))?;
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| js_err(&ctx, &format!("writeFile failed: {e}")))?;
                }
                std::fs::write(&path, text)
                    .map_err(|e| js_err(&ctx, &format!("writeFile failed: {e}")))?;
                Ok(true)
            },
        )?,
    )?;

    let file_exists_state = state.clone();
    obj.set(
        "fileExists",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, rel: String| -> Result<bool, Error> {
                require_permission(&ctx, &file_exists_state, "files")?;
                let path = scoped_path(&file_exists_state, &rel).map_err(|m| js_err(&ctx, &m))?;
                Ok(path.is_file())
            },
        )?,
    )?;

    let list_files_state = state.clone();
    obj.set(
        "listFiles",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, rel: String, recursive: Opt<bool>| -> Result<Vec<String>, Error> {
                require_permission(&ctx, &list_files_state, "files")?;
                let path = scoped_path(&list_files_state, &rel).map_err(|m| js_err(&ctx, &m))?;
                let mut names: Vec<String> = Vec::new();
                if recursive.0.unwrap_or(false) {
                    walk_relative(&path, &path, &mut names)
                        .map_err(|e| js_err(&ctx, &format!("listFiles failed: {e}")))?;
                } else {
                    let entries = std::fs::read_dir(&path)
                        .map_err(|e| js_err(&ctx, &format!("listFiles failed: {e}")))?;
                    for entry in entries.flatten() {
                        let mut name = entry.file_name().to_string_lossy().into_owned();
                        if entry.path().is_dir() {
                            name.push('/');
                        }
                        names.push(name);
                    }
                }
                names.sort();
                Ok(names)
            },
        )?,
    )?;

    let read_bytes_state = state.clone();
    obj.set(
        "readBytes",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, rel: String| -> Result<Value<'js>, Error> {
                require_permission(&ctx, &read_bytes_state, "files")?;
                let path = scoped_path(&read_bytes_state, &rel).map_err(|m| js_err(&ctx, &m))?;
                let bytes = std::fs::read(&path)
                    .map_err(|e| js_err(&ctx, &format!("readBytes failed: {e}")))?;
                let ta = rquickjs::TypedArray::<u8>::new(ctx.clone(), bytes)?;
                ta.into_js(&ctx)
            },
        )?,
    )?;

    let write_bytes_state = state.clone();
    obj.set(
        "writeBytes",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, rel: String, data: Value<'js>| -> Result<bool, Error> {
                require_permission(&ctx, &write_bytes_state, "files")?;
                require_write_allowed(&ctx, &write_bytes_state)?;
                audit_call(&write_bytes_state, "writeBytes");
                let bytes = value_bytes(&ctx, &data)
                    .map_err(|m| js_err(&ctx, &format!("writeBytes failed: {m}")))?;
                let path = scoped_path(&write_bytes_state, &rel).map_err(|m| js_err(&ctx, &m))?;
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| js_err(&ctx, &format!("writeBytes failed: {e}")))?;
                }
                std::fs::write(&path, bytes)
                    .map_err(|e| js_err(&ctx, &format!("writeBytes failed: {e}")))?;
                Ok(true)
            },
        )?,
    )?;

    let delete_file_state = state.clone();
    obj.set(
        "deleteFile",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, rel: String| -> Result<bool, Error> {
                require_permission(&ctx, &delete_file_state, "files")?;
                require_write_allowed(&ctx, &delete_file_state)?;
                audit_call(&delete_file_state, "deleteFile");
                let path = scoped_path(&delete_file_state, &rel).map_err(|m| js_err(&ctx, &m))?;
                std::fs::remove_file(&path)
                    .map_err(|e| js_err(&ctx, &format!("deleteFile failed: {e}")))?;
                Ok(true)
            },
        )?,
    )?;

    let copy_file_state = state.clone();
    obj.set(
        "copyFile",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, from: String, to: String| -> Result<bool, Error> {
                require_permission(&ctx, &copy_file_state, "files")?;
                require_write_allowed(&ctx, &copy_file_state)?;
                audit_call(&copy_file_state, "copyFile");
                let src = scoped_path(&copy_file_state, &from).map_err(|m| js_err(&ctx, &m))?;
                let dst = scoped_path(&copy_file_state, &to).map_err(|m| js_err(&ctx, &m))?;
                if let Some(parent) = dst.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| js_err(&ctx, &format!("copyFile failed: {e}")))?;
                }
                std::fs::copy(&src, &dst)
                    .map_err(|e| js_err(&ctx, &format!("copyFile failed: {e}")))?;
                Ok(true)
            },
        )?,
    )?;

    let move_file_closure = {
        let move_state = state.clone();
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, from: String, to: String| -> Result<bool, Error> {
                require_permission(&ctx, &move_state, "files")?;
                require_write_allowed(&ctx, &move_state)?;
                audit_call(&move_state, "moveFile");
                let src = scoped_path(&move_state, &from).map_err(|m| js_err(&ctx, &m))?;
                let dst = scoped_path(&move_state, &to).map_err(|m| js_err(&ctx, &m))?;
                if let Some(parent) = dst.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| js_err(&ctx, &format!("moveFile failed: {e}")))?;
                }
                std::fs::rename(&src, &dst)
                    .map_err(|e| js_err(&ctx, &format!("moveFile failed: {e}")))?;
                Ok(true)
            },
        )?
    };
    obj.set("moveFile", move_file_closure.clone())?;
    obj.set("renameFile", move_file_closure)?;

    let create_folder_state = state.clone();
    obj.set(
        "createFolder",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, rel: String| -> Result<bool, Error> {
                require_permission(&ctx, &create_folder_state, "files")?;
                require_write_allowed(&ctx, &create_folder_state)?;
                audit_call(&create_folder_state, "createFolder");
                let path =
                    scoped_path(&create_folder_state, &rel).map_err(|m| js_err(&ctx, &m))?;
                std::fs::create_dir_all(&path)
                    .map_err(|e| js_err(&ctx, &format!("createFolder failed: {e}")))?;
                Ok(true)
            },
        )?,
    )?;

    let delete_folder_state = state.clone();
    obj.set(
        "deleteFolder",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, rel: String, recursive: Opt<bool>| -> Result<bool, Error> {
                require_permission(&ctx, &delete_folder_state, "files")?;
                require_write_allowed(&ctx, &delete_folder_state)?;
                audit_call(&delete_folder_state, "deleteFolder");
                let path =
                    scoped_path(&delete_folder_state, &rel).map_err(|m| js_err(&ctx, &m))?;
                if recursive.0.unwrap_or(false) {
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_dir(&path)
                }
                .map_err(|e| js_err(&ctx, &format!("deleteFolder failed: {e}")))?;
                Ok(true)
            },
        )?,
    )?;

    let file_info_state = state.clone();
    obj.set(
        "fileInfo",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, rel: String| -> Result<Value<'js>, Error> {
                require_permission(&ctx, &file_info_state, "files")?;
                let path = scoped_path(&file_info_state, &rel).map_err(|m| js_err(&ctx, &m))?;
                let Ok(meta) = std::fs::metadata(&path) else {
                    return Ok(Value::new_null(ctx.clone()));
                };
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let info = Object::new(ctx.clone())?;
                info.set("name", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())?;
                info.set("path", rel.replace('\\', "/"))?;
                info.set("isFile", meta.is_file())?;
                info.set("isDir", meta.is_dir())?;
                info.set("size", meta.len())?;
                info.set("modified", modified)?;
                info.into_js(&ctx)
            },
        )?,
    )?;

    let play_audio_state = state.clone();
    obj.set(
        "playAudio",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, rel: String| -> Result<bool, Error> {
                require_permission(&ctx, &play_audio_state, "media")?;
                let path = scoped_path(&play_audio_state, &rel).map_err(|m| js_err(&ctx, &m))?;
                audio_play_file(&path)
                    .map(|_| true)
                    .map_err(|m| js_err(&ctx, &format!("playAudio failed: {m}")))
            },
        )?,
    )?;

    let stop_audio_state = state.clone();
    obj.set(
        "stopAudio",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<bool, Error> {
            require_permission(&ctx, &stop_audio_state, "media")?;
            Ok(audio_stop())
        })?,
    )?;

    let registry_read_state = state.clone();
    obj.set(
        "registryRead",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, root: String, path: String, name: String| -> Result<String, Error> {
                require_permission(&ctx, &registry_read_state, "registry")?;
                registry_read_string(&root, &path, &name)
                    .map_err(|m| js_err(&ctx, &format!("registryRead failed: {m}")))
            },
        )?,
    )?;

    let registry_write_state = state.clone();
    obj.set(
        "registryWriteString",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  root: String,
                  path: String,
                  name: String,
                  value: String|
                  -> Result<bool, Error> {
                require_permission(&ctx, &registry_write_state, "registry")?;
                require_write_allowed(&ctx, &registry_write_state)?;
                audit_call(&registry_write_state, "registryWriteString");
                registry_write_string(&root, &path, &name, &value)
                    .map(|_| true)
                    .map_err(|m| js_err(&ctx, &format!("registryWriteString failed: {m}")))
            },
        )?,
    )?;

    let wifi_state = state.clone();
    obj.set(
        "wifi",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>, Error> {
            require_permission(&ctx, &wifi_state, "wifi")?;
            let info = wifi_info().map_err(|m| js_err(&ctx, &format!("wifi failed: {m}")))?;
            let obj = Object::new(ctx.clone())?;
            obj.set("ssid", info.ssid)?;
            obj.set("profile", info.profile)?;
            obj.set("signal", info.signal)?;
            obj.set("connected", info.connected)?;
            obj.into_js(&ctx)
        })?,
    )?;

    let wifi_connect_state = state.clone();
    obj.set(
        "wifiConnect",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, ssid: String, password: Opt<String>| -> Result<bool, Error> {
                require_permission(&ctx, &wifi_connect_state, "wifi")?;
                wifi_connect(&ssid, password.0.as_deref())
                    .map(|_| true)
                    .map_err(|m| js_err(&ctx, &format!("wifiConnect failed: {m}")))
            },
        )?,
    )?;

    let brightness_state = state.clone();
    obj.set(
        "brightness",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<u32, Error> {
            require_permission(&ctx, &brightness_state, "brightness")?;
            brightness_get().map_err(|m| js_err(&ctx, &format!("brightness failed: {m}")))
        })?,
    )?;

    let set_brightness_state = state.clone();
    obj.set(
        "setBrightness",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, level: u32| -> Result<bool, Error> {
                require_permission(&ctx, &set_brightness_state, "brightness")?;
                brightness_set(level)
                    .map(|_| true)
                    .map_err(|m| js_err(&ctx, &format!("setBrightness failed: {m}")))
            },
        )?,
    )?;

    let focus_state = state.clone();
    obj.set(
        "focusWindow",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, title: String| -> Result<bool, Error> {
                require_permission(&ctx, &focus_state, "windows")?;
                Ok(focus_window_title(&title))
            },
        )?,
    )?;

    let close_window_state = state.clone();
    obj.set(
        "closeAppWindow",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, title: String| -> Result<bool, Error> {
                require_permission(&ctx, &close_window_state, "windows")?;
                Ok(close_app_window_title(&title))
            },
        )?,
    )?;

    let kill_state = state.clone();
    obj.set(
        "killProcess",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, exe_name: String| -> Result<bool, Error> {
                require_permission(&ctx, &kill_state, "processes")?;
                audit_call(&kill_state, "killProcess");
                Ok(kill_process_name(&exe_name))
            },
        )?,
    )?;

    let media_session_state = state.clone();
    obj.set(
        "mediaSession",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Value<'js>, Error> {
            require_permission(&ctx, &media_session_state, "media")?;
            let (available, playing, status, title, artist) = smtc_state();
            let obj = Object::new(ctx.clone())?;
            obj.set("available", available)?;
            obj.set("playing", playing)?;
            obj.set("status", status)?;
            obj.set("title", title)?;
            obj.set("artist", artist)?;
            obj.into_js(&ctx)
        })?,
    )?;

    let toast_state = state.clone();
    obj.set(
        "toast",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, title: String, body: String| -> Result<bool, Error> {
                require_permission(&ctx, &toast_state, "notify")?;
                Ok(toast_show(&title, &body))
            },
        )?,
    )?;

    let screenshot_region_state = state.clone();
    obj.set(
        "screenshotRegion",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  x: i32,
                  y: i32,
                  w: i32,
                  h: i32,
                  path: Opt<String>|
                  -> Result<String, Error> {
                require_permission(&ctx, &screenshot_region_state, "screenshot")?;
                audit_call(&screenshot_region_state, "screenshotRegion");
                let target = match path.0 {
                    Some(p) => resolve_asset(&screenshot_region_state, &p),
                    None => screenshot_region_state.base_dir.join("screenshot.bmp"),
                };
                screenshot_bmp_region(&target, x, y, w, h)
                    .map_err(|m| js_err(&ctx, &format!("screenshotRegion failed: {m}")))?;
                Ok(target.to_string_lossy().into_owned())
            },
        )?,
    )?;

    let clip_formats_state = state.clone();
    obj.set(
        "clipboardFormats",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Vec<String>, Error> {
            require_permission(&ctx, &clip_formats_state, "clipboard")?;
            Ok(clipboard_formats())
        })?,
    )?;

    let clip_files_state = state.clone();
    obj.set(
        "clipboardFiles",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Vec<String>, Error> {
            require_permission(&ctx, &clip_files_state, "clipboard")?;
            Ok(clipboard_files())
        })?,
    )?;

    let printers_state = state.clone();
    obj.set(
        "printers",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Vec<String>, Error> {
            require_permission(&ctx, &printers_state, "devices")?;
            printers_list().map_err(|m| js_err(&ctx, &format!("printers failed: {m}")))
        })?,
    )?;

    let bluetooth_state = state.clone();
    obj.set(
        "bluetoothDevices",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> Result<Vec<String>, Error> {
            require_permission(&ctx, &bluetooth_state, "devices")?;
            bluetooth_list().map_err(|m| js_err(&ctx, &format!("bluetoothDevices failed: {m}")))
        })?,
    )?;

    let watch_folder_state = state.clone();
    obj.set(
        "watchFolder",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, rel: String, cb: Function<'js>| -> Result<bool, Error> {
                require_permission(&ctx, &watch_folder_state, "files")?;
                let folder =
                    scoped_path(&watch_folder_state, &rel).map_err(|m| js_err(&ctx, &m))?;
                if !folder.is_dir() {
                    return Err(js_err(&ctx, &format!("watchFolder: '{rel}' is not a folder")));
                }
                let register: Function<'js> = ctx
                    .globals()
                    .get("__fluidosRegisterWatch")
                    .map_err(|e| js_err(&ctx, &format!("watchFolder failed: {e}")))?;
                let _ = register
                    .call::<_, Value>((cb,))
                    .map_err(|e| js_err(&ctx, &format!("watchFolder failed: {e}")))?;
                spawn_file_watcher(watch_folder_state.clone(), folder);
                Ok(true)
            },
        )?,
    )?;

    Ok(obj)
}

fn format_args<'js>(ctx: &Ctx<'js>, args: &Rest<Value<'js>>) -> String {
    args.iter()
        .map(|v| value_to_string(ctx, v))
        .collect::<Vec<_>>()
        .join(" ")
}

fn setup_globals<'js>(ctx: Ctx<'js>, state: &Arc<ScriptState>) -> Result<(), Error> {
    // Fresh script: reset lifecycle (headless) state.
    ALIVE_DECLARED.store(false, std::sync::atomic::Ordering::SeqCst);
    STAY_DECIDED.store(false, std::sync::atomic::Ordering::SeqCst);
    STAY_ALIVE.store(false, std::sync::atomic::Ordering::SeqCst);
    let globals = ctx.globals();

    // console.* -> tracing (visible in the app console next to test logs).
    let console = Object::new(ctx.clone())?;
    console.set(
        "log",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            tracing::info!(target: "js", "{}", format_args(&ctx, &args));
        })?,
    )?;
    console.set(
        "warn",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            tracing::warn!(target: "js", "{}", format_args(&ctx, &args));
        })?,
    )?;
    console.set(
        "error",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            tracing::error!(target: "js", "{}", format_args(&ctx, &args));
        })?,
    )?;
    globals.set("console", console)?;

    // Engine.* object.
    let engine = Object::new(ctx.clone())?;
    engine.set("version", SCRIPT_API_VERSION)?;
    let create_state = state.clone();
    engine.set(
        "createWindow",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, opts: Object<'js>| -> Result<Object<'js>, Error> {
                let options =
                    parse_options(&opts).map_err(|m| js_err(&ctx, &m))?;
                let id = engine_win::create_window(&options, Vec::new())
                    .map_err(|e| js_err(&ctx, &format!("createWindow failed: {e}")))?;
                *create_state.last_window.lock().unwrap() = Some(id);
                make_window_handle(ctx, id, &create_state)
            },
        )?,
    )?;
    engine.set(
        "closeWindow",
        Function::new(ctx.clone(), move |ctx: Ctx<'_>, target: Value<'_>| -> Result<(), Error> {
            let id = value_window_id(&target).map_err(|m| js_err(&ctx, &m))?;
            engine_win::close_window(id)
                .map_err(|e| js_err(&ctx, &format!("closeWindow failed: {e}")))
        })?,
    )?;
    let fetch_state = state.clone();
    engine.set(
        "fetch",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, url: String, rest: Rest<Value<'js>>| -> Result<Value<'js>, Error> {
                require_permission(&ctx, &fetch_state, "network")?;
                let opts = parse_net_opts(&ctx, rest.first()).map_err(|m| js_err(&ctx, &m))?;
                let limits = effective_net_limits(&fetch_state);
                let (conn, status) = http_open(&opts, &url, "")
                    .map_err(|m| js_err(&ctx, &format!("fetch failed: {m}")))?;
                let mut body: Vec<u8> = Vec::new();
                let read = {
                    let mut sink = |chunk: &[u8]| -> Result<(), String> {
                        body.extend_from_slice(chunk);
                        Ok(())
                    };
                    http_read_chunks(conn.request, limits.buffer, &mut sink)
                };
                conn.close();
                read.map_err(|m| js_err(&ctx, &format!("fetch failed: {m}")))?;
                let info = Object::new(ctx.clone())?;
                info.set("status", status)?;
                info.set("ok", (200..400).contains(&status))?;
                info.set("text", String::from_utf8_lossy(&body).into_owned())?;
                let bytes = rquickjs::TypedArray::<u8>::new(ctx.clone(), body)?;
                info.set("bytes", bytes)?;
                info.into_js(&ctx)
            },
        )?,
    )?;
    let download_state = state.clone();
    engine.set(
        "download",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  url: String,
                  dest: String,
                  rest: Rest<Value<'js>>|
             -> Result<Value<'js>, Error> {
                require_permission(&ctx, &download_state, "network")?;
                require_write_allowed(&ctx, &download_state)?;
                audit_call(&download_state, "download");
                let opts = parse_net_opts(&ctx, rest.first()).map_err(|m| js_err(&ctx, &m))?;
                let limits = effective_net_limits(&download_state);
                let path = download_path(&download_state, &dest.clone())
                    .map_err(|m| js_err(&ctx, &m))?;
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| js_err(&ctx, &format!("download failed: {e}")))?;
                }
                let mut file = std::fs::File::create(&path)
                    .map_err(|e| js_err(&ctx, &format!("download failed: {e}")))?;
                let (conn, status) = http_open(&opts, &url, "")
                    .map_err(|m| js_err(&ctx, &format!("download failed: {m}")))?;
                let result = {
                    use std::io::Write;
                    let mut sink = |chunk: &[u8]| -> Result<(), String> {
                        file.write_all(chunk).map_err(|e| e.to_string())
                    };
                    http_read_chunks(conn.request, limits.disk, &mut sink)
                };
                conn.close();
                match result {
                    Ok(written) => {
                        let info = Object::new(ctx.clone())?;
                        info.set("status", status)?;
                        info.set("ok", (200..400).contains(&status))?;
                        info.set("path", dest.clone())?;
                        info.set("bytesWritten", written)?;
                        info.into_js(&ctx)
                    }
                    Err(m) => {
                        drop(file);
                        let _ = std::fs::remove_file(&path);
                        Err(js_err(&ctx, &format!("download failed: {m}")))
                    }
                }
            },
        )?,
    )?;
    let stream_state = state.clone();
    engine.set(
        "fetchStream",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, url: String, rest: Rest<Value<'js>>| -> Result<Value<'js>, Error> {
                require_permission(&ctx, &stream_state, "network")?;
                let opts_value = rest.first().cloned();
                let opts = parse_net_opts(&ctx, opts_value.as_ref()).map_err(|m| js_err(&ctx, &m))?;
                let on_chunk: Function<'js> = {
                    let obj = opts_value
                        .as_ref()
                        .and_then(|v| v.as_object())
                        .ok_or_else(|| js_err(&ctx, "fetchStream requires an options object with onChunk"))?;
                    get_opt::<Function<'js>>(obj, "onChunk")
                        .map_err(|m| js_err(&ctx, &m))?
                        .ok_or_else(|| js_err(&ctx, "fetchStream requires an onChunk callback"))?
                };
                let limits = effective_net_limits(&stream_state);
                let (conn, status) = http_open(&opts, &url, "")
                    .map_err(|m| js_err(&ctx, &format!("fetchStream failed: {m}")))?;
                let mut seen: u64 = 0;
                let result = {
                    let mut sink = |chunk: &[u8]| -> Result<(), String> {
                        seen += chunk.len() as u64;
                        let ta = rquickjs::TypedArray::<u8>::new_copy(ctx.clone(), chunk.to_vec())
                            .map_err(|e| e.to_string())?;
                        on_chunk
                            .call::<_, Value>((ta, seen))
                            .map_err(|e| e.to_string())?;
                        Ok(())
                    };
                    http_read_chunks(conn.request, limits.stream, &mut sink)
                };
                conn.close();
                match result {
                    Ok(total) => {
                        let info = Object::new(ctx.clone())?;
                        info.set("status", status)?;
                        info.set("ok", (200..400).contains(&status))?;
                        info.set("total", total)?;
                        info.into_js(&ctx)
                    }
                    Err(m) => Err(js_err(&ctx, &format!("fetchStream failed: {m}"))),
                }
            },
        )?,
    )?;
    let ws_state = state.clone();
    engine.set(
        "webSocket",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, url: String, rest: Rest<Value<'js>>| -> Result<Value<'js>, Error> {
                require_permission(&ctx, &ws_state, "network")?;
                let mut extra = format!(
                    "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n",
                    websocket_key()
                );
                let mut timeout_ms: i32 = 15_000;
                if let Some(v) = rest.first() {
                    if let Some(o) = v.as_object() {
                        if let Ok(Some(t)) = get_opt::<i64>(o, "timeoutMs") {
                            timeout_ms = t.clamp(0, 600_000) as i32;
                        }
                        if let Ok(Some(protos)) = get_opt::<rquickjs::Array>(o, "protocols") {
                            let names: Vec<String> = (0..protos.len())
                                .filter_map(|i| protos.get::<String>(i).ok())
                                .collect();
                            if !names.is_empty() {
                                extra.push_str(&format!(
                                    "Sec-WebSocket-Protocol: {}\r\n",
                                    names.join(", ")
                                ));
                            }
                        }
                    }
                }
                let spec = NetOpts {
                    method: "GET".to_string(),
                    timeout_ms,
                    upgrade_ws: true,
                    ..NetOpts::default()
                };
                // http_open only speaks http/https; a websocket URL is
                // the same upgrade over the matching secure/plain scheme.
                let url = if let Some(r) = url.strip_prefix("wss://") {
                    format!("https://{r}")
                } else if let Some(r) = url.strip_prefix("ws://") {
                    format!("http://{r}")
                } else {
                    url
                };
                let (conn, status) = http_open(&spec, &url, &extra)
                    .map_err(|m| js_err(&ctx, &format!("websocket failed: {m}")))?;
                if status != 101 {
                    conn.close();
                    return Err(js_err(
                        &ctx,
                        &format!("websocket upgrade refused (status {status})"),
                    ));
                }
                let socket = unsafe {
                    windows::Win32::Networking::WinHttp::WinHttpWebSocketCompleteUpgrade(
                        conn.request as *const core::ffi::c_void,
                        0,
                    )
                };
                if socket.is_null() {
                    conn.close();
                    return Err(js_err(&ctx, "websocket upgrade failed"));
                }
                let id = {
                    let mut seq = ws_state.socket_seq.lock().unwrap();
                    *seq += 1;
                    *seq
                };
                ws_state
                    .sockets
                    .lock()
                    .unwrap()
                    .insert(id, (conn.session as usize, conn.connect as usize, socket as usize));
                // Receiver thread: owns the blocking fragment-loop
                // receives for this socket. WinHTTP timeouts cannot be
                // relied on post-upgrade (bound at request creation), so
                // poll() timeout is enforced with recv_timeout instead.
                // A partial message simply stays in this thread's acc.
                let (ws_tx, ws_rx) = std::sync::mpsc::sync_channel::<WsEvent>(1);
                ws_state
                    .ws_receivers
                    .lock()
                    .unwrap()
                    .insert(id, std::sync::Arc::new(ws_rx));
                let ws_cap = effective_net_limits(&ws_state).buffer;
                let raw_socket = socket as usize;
                std::thread::spawn(move || loop {
                    let mut acc: Vec<u8> = Vec::new();
                    let mut is_text = true;
                    loop {
                        let mut buf = vec![0u8; 65536];
                        let mut read: u32 = 0;
                        let mut btype = windows::Win32::Networking::WinHttp::WINHTTP_WEB_SOCKET_BUFFER_TYPE(0);
                        let rc = unsafe {
                            windows::Win32::Networking::WinHttp::WinHttpWebSocketReceive(
                                raw_socket as *const core::ffi::c_void,
                                buf.as_mut_ptr() as *mut core::ffi::c_void,
                                buf.len() as u32,
                                &mut read,
                                &mut btype,
                            )
                        };
                        if rc == 12002 {
                            continue; // session timeout: keep waiting
                        }
                        if rc != 0 || btype.0 == 4 {
                            let _ = ws_tx.send(WsEvent::Close);
                            return;
                        }
                        let complete = match btype.0 {
                            0 => {
                                is_text = false;
                                true
                            }
                            2 => {
                                is_text = true;
                                true
                            }
                            1 => {
                                is_text = false;
                                false
                            }
                            3 => {
                                is_text = true;
                                false
                            }
                            _ => false,
                        };
                        acc.extend_from_slice(&buf[..read as usize]);
                        if acc.len() as u64 > ws_cap {
                            let _ = ws_tx.send(WsEvent::OverLimit);
                            return;
                        }
                        if complete {
                            break;
                        }
                    }
                    if ws_tx.send(WsEvent::Msg(is_text, acc)).is_err() {
                        return; // receiver gone (socket closed)
                    }
                });
                let handle = Object::new(ctx.clone())?;
                let sockets_send = ws_state.sockets.clone();
                handle.set(
                    "send",
                    Function::new(
                        ctx.clone(),
                        move |ctx: Ctx<'js>, data: Value<'js>| -> Result<bool, Error> {
                            let (bytes, is_text) = if let Some(s) = data.as_string() {
                                (
                                    s.to_string_lossy()
                                        .map(|t| t.into_bytes())
                                        .map_err(|e| js_err(&ctx, &e.to_string()))?,
                                    true,
                                )
                            } else {
                                (
                                    value_bytes(&ctx, &data).map_err(|m| js_err(&ctx, &m))?,
                                    false,
                                )
                            };
                            let raw = sockets_send.lock().unwrap().get(&id).map(|t| t.2);
                            let Some(raw) = raw else {
                                return Err(js_err(&ctx, "websocket is closed"));
                            };
                            let rc = unsafe {
                                windows::Win32::Networking::WinHttp::WinHttpWebSocketSend(
                                    raw as *const core::ffi::c_void,
                                    if is_text {
                                        windows::Win32::Networking::WinHttp::WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE
                                    } else {
                                        windows::Win32::Networking::WinHttp::WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE
                                    },
                                    Some(&bytes[..]),
                                )
                            };
                            if rc != 0 {
                                return Err(js_err(&ctx, &format!("websocket send failed ({rc})")));
                            }
                            Ok(true)
                        },
                    )?,
                )?;
                let sockets_poll = ws_state.sockets.clone();
                let receivers_poll = ws_state.ws_receivers.clone();
                handle.set(
                    "poll",
                    Function::new(
                        ctx.clone(),
                        move |ctx: Ctx<'js>, rest: Rest<Value<'js>>| -> Result<Value<'js>, Error> {
                            let timeout_ms: i32 = rest
                                .first()
                                .and_then(|v| v.as_int())
                                .unwrap_or(1000)
                                .clamp(0, 600_000);
                            let entry = sockets_poll.lock().unwrap().get(&id).copied();
                            let Some((_session, _connect, _raw)) = entry else {
                                return Err(js_err(&ctx, "websocket is closed"));
                            };
                            let receiver = receivers_poll.lock().unwrap().get(&id).cloned();
                            let Some(receiver) = receiver else {
                                return Err(js_err(&ctx, "websocket is closed"));
                            };
                            let cleanup = || {
                                let _ = receivers_poll.lock().unwrap().remove(&id);
                                close_websocket_entry(&sockets_poll, id);
                            };
                            match receiver.recv_timeout(std::time::Duration::from_millis(
                                timeout_ms as u64,
                            )) {
                                Ok(WsEvent::Msg(is_text, bytes)) => {
                                    let info = Object::new(ctx.clone())?;
                                    if is_text {
                                        info.set("type", "text")?;
                                        info.set("text", String::from_utf8_lossy(&bytes).into_owned())?;
                                    } else {
                                        info.set("type", "binary")?;
                                        let arr = rquickjs::TypedArray::<u8>::new(ctx.clone(), bytes)?;
                                        info.set("bytes", arr)?;
                                    }
                                    info.into_js(&ctx)
                                }
                                Ok(WsEvent::OverLimit) => {
                                    cleanup();
                                    Err(js_err(
                                        &ctx,
                                        "websocket message exceeds the fetch memory limit for this experience",
                                    ))
                                }
                                Ok(WsEvent::Close)
                                | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                    cleanup();
                                    let info = Object::new(ctx.clone())?;
                                    info.set("type", "close")?;
                                    info.into_js(&ctx)
                                }
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                    Ok(Value::new_null(ctx))
                                }
                            }
                        },
                    )?,
                )?;
                let sockets_close = ws_state.sockets.clone();
                let receivers_close = ws_state.ws_receivers.clone();
                handle.set(
                    "close",
                    Function::new(
                        ctx.clone(),
                        move |_ctx: Ctx<'js>| -> Result<bool, Error> {
                            let _ = receivers_close.lock().unwrap().remove(&id);
                            Ok(close_websocket_entry(&sockets_close, id))
                        },
                    )?,
                )?;
                handle.into_js(&ctx)
            },
        )?,
    )?;
    engine.set(
        "getWindowState",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, target: Value<'js>| -> Result<Value<'js>, Error> {
                let id = value_window_id(&target).map_err(|m| js_err(&ctx, &m))?;
                match engine_win::window_state(id) {
                    Some(info) => make_state_object(ctx.clone(), &info)?.into_js(&ctx),
                    None => Ok(Value::new_null(ctx)),
                }
            },
        )?,
    )?;
    // Lifecycle declaration: Engine.setAlive(true) declares the
    // experience may stay alive headless after its last window closes
    // (still gated by the launcher Headless toggle + the
    // onLastWindowClosed callback returning true).
    engine.set(
        "setAlive",
        Function::new(
            ctx.clone(),
            |_ctx: Ctx<'js>, rest: Rest<Value<'js>>| -> Result<Value<'js>, Error> {
                let v = rest.first().and_then(|x| x.as_bool()).unwrap_or(false);
                ALIVE_DECLARED.store(v, std::sync::atomic::Ordering::SeqCst);
                v.into_js(&_ctx)
            },
        )?,
    )?;
    engine.set(
        "log",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            tracing::info!(target: "js", "{}", format_args(&ctx, &args));
        })?,
    )?;
    engine.set(
        "onEvent",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, func: Function<'js>| {
            register_event(&ctx, None, None, func)
        })?,
    )?;
    // Inter-experience transport: permission-gated raw write of one
    // JSON envelope to the supervisor up-pipe. The JS-facing API
    // (send/broadcast/request/onMessage/onRequest/listExperiences)
    // lives in IX_JS below.
    {
        let ix_state = state.clone();
        globals.set(
            "__fluidosIxSendRaw",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, json: String| -> Result<(), Error> {
                require_permission(&ctx, &ix_state, "messaging")?;
                if !ix_write_line(&json) {
                    return Err(js_err(
                        &ctx,
                        "inter-experience pipe unavailable (no supervisor connection)",
                    ));
                }
                Ok(())
            })?,
        )?;
        let name_state = state.clone();
        engine.set(
            "selfName",
            Function::new(ctx.clone(), move |_ctx: Ctx<'js>| -> Result<String, Error> {
                Ok(name_state.name.clone())
            })?,
        )?;
    }
    engine.set("storage", make_storage_object(ctx.clone(), state)?)?;
    engine.set("system", make_system_object(ctx.clone(), state)?)?;
    globals.set("Engine", engine)?;

    // JS-side timers + event dispatch plumbing.
    ctx.eval::<(), _>(TIMERS_AND_EVENTS_JS)?;
    // Inter-experience messaging API (needs Engine + setTimeout).
    ctx.eval::<(), _>(ix::IX_JS)?;
    Ok(())
}

/// Drain the QuickJS job queue after a callback (promise reactions and
/// async/await continuations). Uses the library's own drain, which runs
/// jobs until the queue is empty; it stops at the first throwing job, so
/// we loop to continue with the rest and log each failure instead of
/// silently dropping the exception.
fn drain_jobs(ctx: &Ctx) {
    for _ in 0..1024 {
        match ctx.drain_jobs() {
            Ok(()) => break,
            Err(_) => {
                let v = ctx.catch();
                tracing::error!(target: "js", "job failed: {}", value_to_string(ctx, &v));
            }
        }
    }
}

fn finish_value(value: &Value) {
    if let Some(promise) = value.as_promise() {
        let _ = promise.finish::<Value>();
    }
}

fn with_current<R>(f: impl FnOnce(Ctx, &ScriptRuntime) -> R) -> Option<R> {
    CURRENT.with(|cell| {
        let guard = cell.borrow();
        guard.as_ref().and_then(|rt| {
            if IN_JS_CALL.with(|busy| busy.get()) {
                tracing::debug!(target: "js", "skipping re-entrant JS runtime access during native message pump");
                return None;
            }
            IN_JS_CALL.with(|busy| busy.set(true));
            struct JsCallGuard;
            impl Drop for JsCallGuard {
                fn drop(&mut self) {
                    IN_JS_CALL.with(|busy| busy.set(false));
                }
            }
            let _js_call_guard = JsCallGuard;
            Some(rt.context.with(|ctx| f(ctx, rt)))
        })
    })
}

fn dispatch_event(ev: UiEvent) {
    if IN_JS_CALL.with(|busy| busy.get()) {
        return;
    }
    let started = std::time::Instant::now();
    arm_js_deadline();
    let _ = with_current(|ctx, _rt| {
        let Ok(func) = ctx.globals().get::<_, Function>("__fluidosDispatchEvent") else {
            return;
        };
        let Ok(obj) = Object::new(ctx.clone()) else {
            return;
        };
        let kind = match ev.kind {
            UiEventKind::MouseMove => "mouseMove",
            UiEventKind::MouseDown => "mouseDown",
            UiEventKind::MouseUp => "mouseUp",
            UiEventKind::MouseDoubleClick => "mouseDoubleClick",
            UiEventKind::KeyDown => "keyDown",
            UiEventKind::KeyUp => "keyUp",
            UiEventKind::Char => "char",
            UiEventKind::AppMessage => "appMessage",
            UiEventKind::HotKey => "hotkey",
            UiEventKind::TrayCallback => "trayCallback",
            UiEventKind::SettingChange => "settingChange",
        };
        let _ = obj.set("type", kind);
        let _ = obj.set("windowId", ev.window_id.0);
        let _ = obj.set("x", ev.x);
        let _ = obj.set("y", ev.y);
        let _ = obj.set("button", ev.button);
        let _ = obj.set("keyCode", ev.key_code);
        let _ = obj.set("char", ev.ch.to_string());
        if let Ok(result) = func.call::<_, Value>((obj,)) {
            finish_value(&result);
        }
        drain_jobs(&ctx);
    });
    // One coalesced, synchronous paint per frame after all JS work.
    engine_win::repaint_all();
    record_js_duration(started.elapsed());
    clear_js_deadline();
}

fn tick_js() {
    if IN_JS_CALL.with(|busy| busy.get()) {
        return;
    }
    let started = std::time::Instant::now();
    arm_js_deadline();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let animating = engine_win::ui_step(now_ms);
    let _ = with_current(|ctx, rt| {
        if let Ok(func) = ctx.globals().get::<_, Function>("__fluidosRafTick") {
            let _ = func.call::<_, Value>((now_ms as f64,));
        }
        if let Ok(func) = ctx.globals().get::<_, Function>("__fluidosTick") {
            if let Ok(result) = func.call::<_, Value>(()) {
                finish_value(&result);
            }
            drain_jobs(&ctx);
        }
        // Lifecycle: the last visible window was destroyed (quit
        // requested). Ask JS once whether to stay alive headless;
        // otherwise quit the loop. Re-arms when a window exists again.
        if engine_win::visible_window_count() > 0 {
            STAY_DECIDED.store(false, std::sync::atomic::Ordering::SeqCst);
            STAY_ALIVE.store(false, std::sync::atomic::Ordering::SeqCst);
        } else if engine_win::quit_requested()
            && !STAY_DECIDED.load(std::sync::atomic::Ordering::SeqCst)
        {
            let declared = ALIVE_DECLARED.load(std::sync::atomic::Ordering::SeqCst);
            let granted = headless_effective(&rt.state);
            let stay = declared
                && granted
                && match ctx.globals().get::<_, Function>("__fluidosShouldStayAlive") {
                    Ok(f) => f
                        .call::<_, Value>((declared, granted))
                        .ok()
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    Err(_) => false,
                };
            STAY_ALIVE.store(stay, std::sync::atomic::Ordering::SeqCst);
            STAY_DECIDED.store(true, std::sync::atomic::Ordering::SeqCst);
            if stay {
                tracing::info!(target: "js", "staying alive headless after last window closed");
            } else {
                engine_win::request_quit();
            }
        }
        // File-watch notifications queued by watcher threads.
        let pending: Vec<String> = CURRENT.with(|cell| {
            cell.borrow()
                .as_ref()
                .map(|rt| {
                    std::mem::take(&mut *rt.state.file_events.lock().unwrap())
                })
                .unwrap_or_default()
        });
        if !pending.is_empty() {
            if let Ok(func) = ctx
                .globals()
                .get::<_, Function>("__fluidosNotifyFileChanged")
            {
                let _ = func.call::<_, Value>((pending,));
                drain_jobs(&ctx);
            }
        }
        // Inter-experience deliveries queued by the down-pipe reader
        // thread. Dropped (with a warning) while the messaging
        // permission is off for this experience.
        let ix_batch: Vec<serde_json::Value> = ix::take_incoming();
        if !ix_batch.is_empty() {
            if load_grants(&rt.state.grants_path)
                .iter()
                .any(|g| g == "messaging")
            {
                match ctx.globals().get::<_, Function>("__fluidosIxPump") {
                    Ok(func) => {
                        tracing::debug!(target: "js", count = ix_batch.len(), "dispatching inter-experience batch to JS pump");
                        if let Ok(json) = serde_json::to_string(&ix_batch) {
                            let _ = func.call::<_, Value>((json,));
                            drain_jobs(&ctx);
                        } else {
                            tracing::warn!(target: "js", "inter-experience batch could not be serialized; dropped");
                        }
                    }
                    Err(_) => ix::warn_pump_missing_once(ix_batch.len()),
                }
            } else {
                tracing::warn!(
                    target: "js",
                    dropped = ix_batch.len(),
                    "inter-experience messages dropped: 'messaging' permission is off"
                );
            }
        }
    });
    // Rust-side animations advance on the vsync-paced tick even when JS is idle.
    if animating {
        engine_win::repaint_all();
    }
    record_js_duration(started.elapsed());
    clear_js_deadline();
}

// --- JS execution deadline (resource limit) ---
// The QuickJS interrupt handler polls this thread-local deadline while
// script code runs (top-level eval, event handlers, timer callbacks).
// A script stuck in a long/infinite loop gets interrupted with a JS
// exception instead of hanging its runtime process forever; the
// supervisor's heartbeat watchdog is the backstop.
thread_local! {
    static JS_DEADLINE: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

fn arm_js_deadline() {
    JS_DEADLINE.with(|cell| cell.set(Some(std::time::Instant::now() + std::time::Duration::from_secs(10))));
}

fn clear_js_deadline() {
    JS_DEADLINE.with(|cell| cell.set(None));
}

// --- JS handler timing (profiling) ---
// Last and max durations (ms) of event/tick JS dispatch, plus a count.
// Process-wide atomics (not thread-local): the runtime heartbeat
// thread reads them while the UI thread dispatches JS. The runtime
// heartbeat reports these to the supervisor as
// `STATS ... js_last=.. js_max=..` lines; the launcher panel and logs
// are the only surfaces (never an overlay on experience windows).
static JS_LAST_MS_BITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static JS_MAX_MS_BITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static JS_DISPATCH_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn record_js_duration(elapsed: std::time::Duration) {
    use std::sync::atomic::Ordering;
    let ms = elapsed.as_secs_f64() * 1000.0;
    JS_LAST_MS_BITS.store(ms.to_bits(), Ordering::SeqCst);
    let prev_max = f64::from_bits(JS_MAX_MS_BITS.load(Ordering::SeqCst));
    if ms > prev_max {
        JS_MAX_MS_BITS.store(ms.to_bits(), Ordering::SeqCst);
    }
    JS_DISPATCH_COUNT.fetch_add(1, Ordering::SeqCst);
    if ms > 100.0 {
        tracing::warn!(js_ms = ms, "slow JS handler (>100ms)");
    }
}

/// `(last_ms, max_ms, dispatch_count)` for JS event/tick handlers
/// (0.0 before the first dispatch).
pub fn js_stats() -> (f64, f64, u64) {
    use std::sync::atomic::Ordering;
    (
        f64::from_bits(JS_LAST_MS_BITS.load(Ordering::SeqCst)),
        f64::from_bits(JS_MAX_MS_BITS.load(Ordering::SeqCst)),
        JS_DISPATCH_COUNT.load(Ordering::SeqCst),
    )
}

fn sanitize_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    if cleaned.is_empty() {
        "experience".to_string()
    } else {
        cleaned
    }
}

fn storage_path_for(name: &str) -> PathBuf {
    // Host may redirect the data root via config (FLUIDOS_DATA_DIR env,
    // absolute path). Supervisor sets it for runtime children; direct
    // mode sets it in-process from the same config.
    if let Ok(dir) = std::env::var("FLUIDOS_DATA_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join(sanitize_name(name)).join("storage.json");
        }
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    exe_dir.join("data").join(sanitize_name(name)).join("storage.json")
}

fn resolve_entry(path: &Path) -> CoreResult<(String, PathBuf, PathBuf)> {
    if path.is_dir() {
        let base_dir = path.to_path_buf();
        let mut name = base_dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "experience".to_string());
        let mut entry_name = "main.js".to_string();
        let manifest = base_dir.join("experience.json");
        if manifest.exists() {
            let text = std::fs::read_to_string(&manifest).map_err(|e| {
                err(format!("cannot read manifest {}: {e}", manifest.display()))
            })?;
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(n) = value.get("name").and_then(|v| v.as_str()) {
                    name = n.to_string();
                }
                for key in ["main", "entry", "script"] {
                    if let Some(e) = value.get(key).and_then(|v| v.as_str()) {
                        entry_name = e.to_string();
                        break;
                    }
                }
            }
        }
        Ok((name, base_dir.clone(), base_dir.join(entry_name)))
    } else {
        let base_dir = path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "experience".to_string());
        Ok((name, base_dir, path.to_path_buf()))
    }
}

/// Run a dropped `.js` file or experience folder. Replaces any previously
/// running script (its JS context, timers and handlers are dropped).
/// Called on the UI thread (from drag-drop, CLI args).
pub fn run_dropped(path: &Path) -> CoreResult<()> {
    let (name, base_dir, entry) = resolve_entry(path)?;
    let source = std::fs::read_to_string(&entry)
        .map_err(|e| err(format!("cannot read script {}: {e}", entry.display())))?;
    let storage_path = storage_path_for(&name);
    let grants_path = storage_path.with_file_name("permissions.json");
    let state = Arc::new(ScriptState {
        name: name.clone(),
        base_dir,
        storage_path,
        grants_path,
        last_window: std::sync::Mutex::new(None),
        file_events: Arc::new(std::sync::Mutex::new(Vec::new())),
        watch_handles: Arc::new(std::sync::Mutex::new(Vec::new())),
        hotkey_seq: std::sync::Mutex::new(0),
        sockets: Arc::new(std::sync::Mutex::new(HashMap::new())),
        socket_seq: std::sync::Mutex::new(0),
        ws_receivers: Arc::new(std::sync::Mutex::new(HashMap::new())),
        entry_path: entry.clone(),
    });

    // Close watcher handles owned by the previous script (if any) before
    // replacing CURRENT: their threads then fail reads and exit.
    CURRENT.with(|cell| {
        if let Some(old) = cell.borrow_mut().take() {
            let handles = old.state.watch_handles.lock().unwrap().drain(..).collect::<Vec<_>>();
            drop(old);
            for handle in handles {
                use windows::Win32::Foundation::{CloseHandle, HANDLE};
                unsafe {
                    let _ = CloseHandle(HANDLE(handle as *mut core::ffi::c_void));
                }
            }
        }
    });

    let runtime = Runtime::new().map_err(|e| err(format!("Runtime::new failed: {e}")))?;
    runtime.set_interrupt_handler(Some(Box::new(|| {
        JS_DEADLINE.with(|cell| {
            cell.get()
                .map(|deadline| std::time::Instant::now() > deadline)
                .unwrap_or(false)
        })
    })));
    let context = rquickjs::Context::full(&runtime)
        .map_err(|e| err(format!("Context::full failed: {e}")))?;
    CURRENT.with(|cell| {
        *cell.borrow_mut() = Some(ScriptRuntime { _runtime: runtime, context, state: state.clone() });
    });

    // Route native events/ticks into the live script (re-registered per run;
    // the handlers always talk to whatever CURRENT holds).
    engine_win::set_event_handler(Some(Box::new(dispatch_event)));
    engine_win::set_tick_handler(Some(Box::new(tick_js)));

    arm_js_deadline();
    let result = with_current(|ctx, rt| -> Result<(), Error> {
        setup_globals(ctx.clone(), &rt.state)?;
        let promise = ctx.eval_promise(source.into_bytes())?;
        match promise.finish::<Value>() {
            Ok(_) => Ok(()),
            Err(Error::WouldBlock) => {
                // Script is suspended on a timer/event await; the tick and
                // event dispatch keep driving it from the message loop.
                Ok(())
            }
            Err(e) => Err(e),
        }
    });
    clear_js_deadline();

    match result {
        Some(Ok(())) => {
            tracing::info!(experience = %name, entry = %entry.display(), "script running (Build 2 JS input port)");
            Ok(())
        }
        Some(Err(e)) => {
            let detail = with_current(|ctx, _rt| value_to_string(&ctx, &ctx.catch()))
                .unwrap_or_default();
            Err(err(format!(
                "script '{name}' failed: {e}{}",
                if detail.is_empty() || detail == "null" {
                    String::new()
                } else {
                    format!(" | JS exception: {detail}")
                }
            )))
        }
        None => Err(err("script runtime was not installed".to_string())),
    }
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
            "fluidos-script-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn folder_defaults_to_main_js_and_folder_name() {
        let root = temp_dir("folder-defaults");
        let folder = root.join("my-widget");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("main.js"), "console.log('hi')").unwrap();
        let (name, base, entry) = resolve_entry(&folder).unwrap();
        assert_eq!(name, "my-widget");
        assert_eq!(base, folder);
        assert_eq!(entry, folder.join("main.js"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn manifest_overrides_name_and_entry() {
        let root = temp_dir("manifest");
        let folder = root.join("whatever");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("experience.json"),
            r#"{"name":"Pretty Name","main":"app.js"}"#,
        )
        .unwrap();
        let (name, _base, entry) = resolve_entry(&folder).unwrap();
        assert_eq!(name, "Pretty Name");
        assert_eq!(entry, folder.join("app.js"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn single_file_uses_stem_and_own_folder() {
        let root = temp_dir("single");
        let file = root.join("quick-test.js");
        std::fs::write(&file, "// hi").unwrap();
        let (name, base, entry) = resolve_entry(&file).unwrap();
        assert_eq!(name, "quick-test");
        assert_eq!(base, root);
        assert_eq!(entry, file);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sanitize_name_replaces_unsafe_chars() {
        assert_eq!(sanitize_name("my exp!"), "my-exp-");
        assert_eq!(sanitize_name("ok-name_1"), "ok-name_1");
        assert_eq!(sanitize_name(""), "experience");
    }

    #[test]
    fn parse_hotkey_parses_modifiers_and_keys() {
        assert_eq!(parse_hotkey("Control+Alt", "Space").unwrap(), (3, 0x20));
        assert_eq!(parse_hotkey("", "F5").unwrap(), (0, 0x74));
        assert_eq!(parse_hotkey("Shift", "k").unwrap(), (4, b'K' as u32));
        assert!(parse_hotkey("Bogus", "A").is_err());
        assert!(parse_hotkey("Ctrl", "NotAKey").is_err());
    }

    #[test]
    fn scoped_path_rejects_escapes() {
        let root = temp_dir("scoped");
        let folder = root.join("exp");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        let state = ScriptState {
            name: "t".to_string(),
            base_dir: folder.clone(),
            storage_path: folder.join("storage.json"),
            grants_path: folder.join("permissions.json"),
            last_window: std::sync::Mutex::new(None),
            file_events: Arc::new(std::sync::Mutex::new(Vec::new())),
            watch_handles: Arc::new(std::sync::Mutex::new(Vec::new())),
            hotkey_seq: std::sync::Mutex::new(0),
        sockets: Arc::new(std::sync::Mutex::new(HashMap::new())),
        socket_seq: std::sync::Mutex::new(0),
        ws_receivers: Arc::new(std::sync::Mutex::new(HashMap::new())),
        entry_path: folder.join("main.js"),
        };
        assert!(scoped_path(&state, "sub/file.txt").is_ok());
        assert!(scoped_path(&state, "file.txt").is_ok());
        assert!(scoped_path(&state, "../escape.txt").is_err());
        assert!(scoped_path(&state, "sub/../../escape.txt").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn svg_path_parses_straight_segments_and_normalizes() {
        // Square via M/L/H/V/Z with a 100x100 viewBox.
        let pts = parse_svg_path_points("M10 10 H90 V90 H10 Z", Some((100.0, 100.0))).unwrap();
        assert_eq!(pts[0], (0.1, 0.1));
        assert_eq!(pts[1], (0.9, 0.1));
        assert_eq!(pts[2], (0.9, 0.9));
        assert_eq!(pts[3], (0.1, 0.9));
        assert_eq!(pts[4], (0.1, 0.1)); // Z closes to subpath start
        // Relative moves + implicit lineto after M; bbox fit without viewBox.
        let pts = parse_svg_path_points("m 50 50 50 0 0 50 -50 0", None).unwrap();
        assert_eq!(pts[0], (0.0, 0.0));
        assert_eq!(pts[1], (1.0, 0.0));
        assert_eq!(pts[2], (1.0, 1.0));
        assert_eq!(pts[3], (0.0, 1.0));
        // Cubic curves flatten to segments; bbox-fit endpoints are (0,0)->(1,0).
        let pts = parse_svg_path_points("M0 0 C25 100 75 100 100 0", None).unwrap();
        assert!(pts.len() > 10, "cubic should flatten to many points, got {}", pts.len());
        assert_eq!(pts[0], (0.0, 0.0));
        assert_eq!(*pts.last().unwrap(), (1.0, 0.0));
        // Quadratic curves flatten too.
        let pts = parse_svg_path_points("M0 0 Q50 100 100 0", Some((100.0, 100.0))).unwrap();
        assert!(pts.len() > 8);
        assert_eq!(*pts.last().unwrap(), (1.0, 0.0));
        // Arcs remain unsupported (clear error, no silent approximation).
        assert!(parse_svg_path_points("M0 0 A10 10 0 0 1 50 50", None).is_err());
    }

    #[test]
    fn walk_relative_returns_nested_paths_once() {
        let root = temp_dir("walk");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(root.join("notes.txt"), "hi").unwrap();
        std::fs::write(root.join("bin").join("data.bin"), "x").unwrap();
        let mut names = Vec::new();
        walk_relative(&root, &root, &mut names).unwrap();
        names.sort();
        assert_eq!(names, vec!["bin/", "bin/data.bin", "notes.txt"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}

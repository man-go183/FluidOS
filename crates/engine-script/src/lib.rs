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
    Color, DrawCommand, UiEvent, UiEventKind, WindowId, WindowOptions, WindowShape,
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
struct ScriptState {
    base_dir: PathBuf,
    storage_path: PathBuf,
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
}

/// JS-side timers + event registry, installed before the user script runs.
/// Kept in JS so no `Function<'js>` values ever live in Rust structs.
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

fn parse_options(opts: &Object) -> Result<WindowOptions, String> {
    let mut options = WindowOptions::default();
    if let Some(title) = get_opt::<String>(opts, "title")? {
        if !title.is_empty() {
            options.title = title;
        }
    }
    if let Some(x) = get_opt::<i32>(opts, "x")? {
        options.x = x;
    }
    if let Some(y) = get_opt::<i32>(opts, "y")? {
        options.y = y;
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
        let radius_opt = get_opt::<f32>(opts, "radius")?;
        let (name, inline_radius) = match shape.split_once(':') {
            Some((name, rest)) => (name.to_string(), rest.parse::<f32>().ok()),
            None => (shape.clone(), None),
        };
        options.shape = match name.to_ascii_lowercase().as_str() {
            "rect" | "rectangle" => WindowShape::Rectangle,
            "ellipse" => WindowShape::Ellipse,
            "rounded" => WindowShape::Rounded {
                radius: inline_radius.or(radius_opt).unwrap_or(18.0),
            },
            other => {
                return Err(format!(
                    "unknown window shape '{other}' (rect|rounded|ellipse)"
                ))
            }
        };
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
            move |ctx: Ctx<'_>,
                  content: String,
                  x: f32,
                  y: f32,
                  size: f32,
                  color: String,
                  max_width: Opt<f32>|
                  -> Result<(), Error> {
                let parsed = parse_color(&color).map_err(|m| js_err(&ctx, &m))?;
                queue(
                    &ctx,
                    id,
                    DrawCommand::Text {
                        content,
                        x,
                        y,
                        width: max_width.0.unwrap_or(800.0),
                        height: size * 1.8,
                        size,
                        color: parsed,
                    },
                    "text",
                )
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

    Ok(obj)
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
    std::fs::write(path, text)
        .map_err(|e| err(format!("cannot write storage {}: {e}", path.display())))
}

fn make_storage_object<'js>(
    ctx: Ctx<'js>,
    state: &Arc<ScriptState>,
) -> Result<Object<'js>, Error> {
    let obj = Object::new(ctx.clone())?;
    let set_path = state.storage_path.clone();
    obj.set(
        "set",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>, key: String, value: String| -> Result<bool, Error> {
                let mut map = storage_load(&set_path);
                map.insert(key, value);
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

fn format_args<'js>(ctx: &Ctx<'js>, args: &Rest<Value<'js>>) -> String {
    args.iter()
        .map(|v| value_to_string(ctx, v))
        .collect::<Vec<_>>()
        .join(" ")
}

fn setup_globals<'js>(ctx: Ctx<'js>, state: &Arc<ScriptState>) -> Result<(), Error> {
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
    engine.set("storage", make_storage_object(ctx.clone(), state)?)?;
    globals.set("Engine", engine)?;

    // JS-side timers + event dispatch plumbing.
    ctx.eval::<(), _>(TIMERS_AND_EVENTS_JS)?;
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
        guard.as_ref().map(|rt| rt.context.with(|ctx| f(ctx, rt)))
    })
}

fn dispatch_event(ev: UiEvent) {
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
}

fn tick_js() {
    let _ = with_current(|ctx, _rt| {
        if let Ok(func) = ctx.globals().get::<_, Function>("__fluidosTick") {
            if let Ok(result) = func.call::<_, Value>(()) {
                finish_value(&result);
            }
            drain_jobs(&ctx);
        }
    });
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
    let state = Arc::new(ScriptState { base_dir, storage_path });

    let runtime = Runtime::new().map_err(|e| err(format!("Runtime::new failed: {e}")))?;
    let context = rquickjs::Context::full(&runtime)
        .map_err(|e| err(format!("Context::full failed: {e}")))?;
    CURRENT.with(|cell| {
        *cell.borrow_mut() = Some(ScriptRuntime { _runtime: runtime, context, state: state.clone() });
    });

    // Route native events/ticks into the live script (re-registered per run;
    // the handlers always talk to whatever CURRENT holds).
    engine_win::set_event_handler(Some(Box::new(dispatch_event)));
    engine_win::set_tick_handler(Some(Box::new(tick_js)));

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

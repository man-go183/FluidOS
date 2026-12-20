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
    name: String,
    base_dir: PathBuf,
    storage_path: PathBuf,
    grants_path: PathBuf,
    /// Most recently created window (used as notify balloon owner).
    last_window: std::sync::Mutex<Option<WindowId>>,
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

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn load_grants(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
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

fn process_names() -> Result<(u32, Vec<String>), String> {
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
        let mut names: Vec<String> = Vec::new();
        let mut count: u32 = 0;
        let mut result = Process32FirstW(snapshot, &mut entry);
        while result.is_ok() {
            count += 1;
            if names.len() < 24 {
                names.push(wide_slice_string(&entry.szExeFile));
            }
            result = Process32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
        Ok((count, names))
    }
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
        let Ok(icon) = LoadIconW(None, IDI_APPLICATION) else {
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
            false
        }
    }
}

fn screenshot_bmp(path: &Path) -> Result<(), String> {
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
        let width = GetSystemMetrics(SM_CXSCREEN).max(1);
        let height = GetSystemMetrics(SM_CYSCREEN).max(1);
        let bitmap = CreateCompatibleBitmap(screen_dc, width, height);
        if bitmap.0.is_null() {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return Err("CreateCompatibleBitmap failed".to_string());
        }
        let _ = SelectObject(mem_dc, bitmap);
        BitBlt(mem_dc, 0, 0, width, height, screen_dc, 0, 0, SRCCOPY).map_err(|e| e.to_string())?;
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
    engine.set("system", make_system_object(ctx.clone(), state)?)?;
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
    clear_js_deadline();
}

fn tick_js() {
    arm_js_deadline();
    let _ = with_current(|ctx, _rt| {
        if let Ok(func) = ctx.globals().get::<_, Function>("__fluidosTick") {
            if let Ok(result) = func.call::<_, Value>(()) {
                finish_value(&result);
            }
            drain_jobs(&ctx);
        }
    });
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

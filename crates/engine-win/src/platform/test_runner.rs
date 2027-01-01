//! External test-file runner (Build 1 input port).
//!
//! The test script is a plain text file the user edits and drops onto a
//! running window. Each line is one operation crossing the bridge
//! script -> engine-win -> Win32, with expected-vs-actual readbacks logged
//! to a copyable test-log.txt next to the exe. Changing the test file never
//! requires a rebuild. Build 2 replaces this parser with the JS engine.

use super::{
    close_window, create_window, err, get_hwnd, preload_image, set_alpha, set_click_through,
    set_position, set_size, CoreResult, DrawCommand, TestReport, WindowId, WindowOptions,
    WindowShape, WindowStyle, WINDOWS,
};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowRect, IsWindow,
    GWL_EXSTYLE, LAYERED_WINDOW_ATTRIBUTES_FLAGS, WS_EX_TRANSPARENT,
};

struct TestLogger {
    path: PathBuf,
    file: std::fs::File,
    lines: Vec<String>,
    passed: usize,
    failed: usize,
}

impl TestLogger {
    fn new(path: PathBuf) -> CoreResult<Self> {
        let file = std::fs::File::create(&path)
            .map_err(|e| err(format!("cannot create test log {}: {e}", path.display())))?;
        Ok(Self {
            path,
            file,
            lines: Vec::new(),
            passed: 0,
            failed: 0,
        })
    }

    fn line(&mut self, message: String) {
        let _ = writeln!(self.file, "{message}");
        let _ = self.file.flush();
        println!("{message}");
        self.lines.push(message);
    }

    fn pass(&mut self, what: &str, detail: &str) {
        self.passed += 1;
        self.line(format!("PASS {what} -- {detail}"));
    }

    fn fail(&mut self, what: &str, detail: &str) {
        self.failed += 1;
        self.line(format!("FAIL {what} -- {detail}"));
    }

    fn into_report(self) -> TestReport {
        TestReport {
            log_path: self.path,
            lines: self.lines,
            passed: self.passed,
            failed: self.failed,
        }
    }
}

pub fn run_test_file(path: &Path) -> CoreResult<TestReport> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let log_path = exe_dir.join("test-log.txt");
    let mut log = TestLogger::new(log_path)?;
    log.line(format!("FluidOS test run: {}", path.display()));

    let content = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => {
            log.fail("read test file", &format!("cannot read {}: {e}", path.display()));
            log.line(format!(
                "SUMMARY passed={} failed={} (log: {})",
                log.passed,
                log.failed,
                log.path.display()
            ));
            return Ok(log.into_report());
        }
    };

    let mut windows: HashMap<String, WindowId> = HashMap::new();
    for (index, raw_line) in content.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let what = format!("line {}: {line}", index + 1);
        match execute_line(line, &mut windows) {
            Ok(detail) => log.pass(&what, &detail),
            Err(detail) => log.fail(&what, &detail),
        }
    }

    // Present a deterministic final frame for every window created by this
    // run, regardless of when the message loop would next dispatch WM_PAINT.
    super::repaint_all();

    log.line(format!(
        "SUMMARY passed={} failed={} (copyable log: {})",
        log.passed,
        log.failed,
        log.path.display()
    ));
    Ok(log.into_report())
}

fn tokens(line: &str) -> Vec<&str> {
    line.split_whitespace().collect()
}

fn need<'a>(tokens: &[&'a str], count: usize, usage: &str) -> Result<(), String> {
    if tokens.len() < count {
        Err(format!("malformed, expected: {usage}"))
    } else {
        Ok(())
    }
}

fn parse_i32(token: &str, what: &str) -> Result<i32, String> {
    token
        .parse::<i32>()
        .map_err(|_| format!("{what} must be a number, got '{token}'"))
}

fn parse_f32(token: &str, what: &str) -> Result<f32, String> {
    token
        .parse::<f32>()
        .map_err(|_| format!("{what} must be a number, got '{token}'"))
}

fn parse_pair(token: &str, separator: char, what: &str) -> Result<(i32, i32), String> {
    let (a, b) = token
        .split_once(separator)
        .ok_or_else(|| format!("{what} must look like A{separator}B, got '{token}'"))?;
    Ok((parse_i32(a, what)?, parse_i32(b, what)?))
}

fn parse_color(token: &str) -> Result<super::Color, String> {
    let hex = token.strip_prefix('#').unwrap_or(token);
    let value = u32::from_str_radix(hex, 16)
        .map_err(|_| format!("color must be #RRGGBB, got '{token}'"))?;
    Ok(super::Color::new(
        ((value >> 16) & 0xff) as u8,
        ((value >> 8) & 0xff) as u8,
        (value & 0xff) as u8,
        255,
    ))
}

fn lookup<'a>(
    windows: &'a HashMap<String, WindowId>,
    name: &str,
) -> Result<(String, WindowId), String> {
    windows
        .get(name)
        .map(|id| (name.to_string(), *id))
        .ok_or_else(|| format!("unknown window name '{name}' (create it first)"))
}

fn push_command(id: WindowId, command: DrawCommand) -> Result<(), String> {
    let hwnd = get_hwnd(id).map_err(|e| e.to_string())?;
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

fn execute_line(
    line: &str,
    windows: &mut HashMap<String, WindowId>,
) -> Result<String, String> {
    let t = tokens(line);
    match t[0] {
        "log" => Ok(line.trim_start_matches("log").trim().to_string()),
        "create" => execute_create(&t, windows),
        "clear" => {
            need(&t, 3, "clear <name> #RRGGBB")?;
            let (_, id) = lookup(windows, t[1])?;
            push_command(id, DrawCommand::Clear(parse_color(t[2])?))?;
            Ok(format!("cleared window '{}'", t[1]))
        }
        "fill_rect" => {
            need(&t, 7, "fill_rect <name> X Y W H #RRGGBB")?;
            let (_, id) = lookup(windows, t[1])?;
            push_command(
                id,
                DrawCommand::FillRectangle {
                    x: parse_f32(t[2], "X")?,
                    y: parse_f32(t[3], "Y")?,
                    width: parse_f32(t[4], "W")?,
                    height: parse_f32(t[5], "H")?,
                    color: parse_color(t[6])?,
                },
            )?;
            Ok(format!("filled rect on '{}'", t[1]))
        }
        "fill_rounded" => {
            need(&t, 8, "fill_rounded <name> X Y W H RADIUS #RRGGBB")?;
            let (_, id) = lookup(windows, t[1])?;
            push_command(
                id,
                DrawCommand::FillRoundedRectangle {
                    x: parse_f32(t[2], "X")?,
                    y: parse_f32(t[3], "Y")?,
                    width: parse_f32(t[4], "W")?,
                    height: parse_f32(t[5], "H")?,
                    radius: parse_f32(t[6], "RADIUS")?,
                    color: parse_color(t[7])?,
                },
            )?;
            Ok(format!("filled rounded rect on '{}'", t[1]))
        }
        "fill_ellipse" => {
            need(&t, 7, "fill_ellipse <name> CX CY RX RY #RRGGBB")?;
            let (_, id) = lookup(windows, t[1])?;
            push_command(
                id,
                DrawCommand::FillEllipse {
                    cx: parse_f32(t[2], "CX")?,
                    cy: parse_f32(t[3], "CY")?,
                    radius_x: parse_f32(t[4], "RX")?,
                    radius_y: parse_f32(t[5], "RY")?,
                    color: parse_color(t[6])?,
                },
            )?;
            Ok(format!("filled ellipse on '{}'", t[1]))
        }
        "text" => {
            need(&t, 8, "text <name> X Y W H SIZE #RRGGBB <words...>")?;
            let (_, id) = lookup(windows, t[1])?;
            let content = t[8..].join(" ");
            push_command(
                id,
                DrawCommand::Text {
                    content,
                    x: parse_f32(t[2], "X")?,
                    y: parse_f32(t[3], "Y")?,
                    width: parse_f32(t[4], "W")?,
                    height: parse_f32(t[5], "H")?,
                    size: parse_f32(t[6], "SIZE")?,
                    color: parse_color(t[7])?,
                    opts: Default::default(),
                },
            )?;
            Ok(format!("drew text on '{}'", t[1]))
        }
        "image" => {
            need(&t, 7, "image <name> PATH X Y W H [opacity]")?;
            let (_, id) = lookup(windows, t[1])?;
            let opacity = if t.len() > 7 {
                parse_f32(t[7], "opacity")?
            } else {
                1.0
            };
            // Validate the full WIC -> D2D bitmap path synchronously so a
            // broken image FAILs this line instead of vanishing at paint time.
            preload_image(id, &PathBuf::from(t[2]))
                .map_err(|e| format!("image '{}' failed to load: {e}", t[2]))?;
            push_command(
                id,
                DrawCommand::Image {
                    path: PathBuf::from(t[2]),
                    x: parse_f32(t[3], "X")?,
                    y: parse_f32(t[4], "Y")?,
                    width: parse_f32(t[5], "W")?,
                    height: parse_f32(t[6], "H")?,
                    opacity,
                },
            )?;
            Ok(format!("loaded + drew image '{}' on '{}'", t[2], t[1]))
        }
        "set_alpha" => {
            need(&t, 3, "set_alpha <name> 0..255")?;
            let (_, id) = lookup(windows, t[1])?;
            let alpha: u8 = t[2]
                .parse()
                .map_err(|_| format!("alpha must be 0..255, got '{}'", t[2]))?;
            set_alpha(id, alpha).map_err(|e| e.to_string())?;
            Ok(format!("window '{}' alpha set to {alpha}", t[1]))
        }
        "set_clickthrough" => {
            need(&t, 3, "set_clickthrough <name> on|off")?;
            let (_, id) = lookup(windows, t[1])?;
            let on = parse_on_off(t[2])?;
            set_click_through(id, on).map_err(|e| e.to_string())?;
            Ok(format!("window '{}' click-through {}", t[1], t[2]))
        }
        "move" => {
            need(&t, 4, "move <name> X Y")?;
            let (_, id) = lookup(windows, t[1])?;
            set_position(id, parse_i32(t[2], "X")?, parse_i32(t[3], "Y")?)
                .map_err(|e| e.to_string())?;
            Ok(format!("moved '{}' to {},{}", t[1], t[2], t[3]))
        }
        "resize" => {
            need(&t, 4, "resize <name> W H")?;
            let (_, id) = lookup(windows, t[1])?;
            set_size(id, parse_i32(t[2], "W")?, parse_i32(t[3], "H")?)
                .map_err(|e| e.to_string())?;
            Ok(format!("resized '{}' to {}x{}", t[1], t[2], t[3]))
        }
        "close" => {
            need(&t, 2, "close <name>")?;
            let (_, id) = lookup(windows, t[1])?;
            close_window(id).map_err(|e| e.to_string())?;
            Ok(format!("closed '{}'", t[1]))
        }
        "wait" => {
            need(&t, 2, "wait <milliseconds>")?;
            let ms: u64 = t[1]
                .parse()
                .map_err(|_| format!("wait needs milliseconds, got '{}'", t[1]))?;
            std::thread::sleep(Duration::from_millis(ms));
            Ok(format!("waited {ms}ms"))
        }
        "expect_exists" => {
            need(&t, 2, "expect_exists <name>")?;
            let (_, id) = lookup(windows, t[1])?;
            let hwnd = get_hwnd(id).map_err(|e| e.to_string())?;
            let exists = unsafe { IsWindow(hwnd).as_bool() };
            if exists {
                Ok(format!("window '{}' exists", t[1]))
            } else {
                Err(format!("window '{}' does not exist", t[1]))
            }
        }
        "expect_missing" => {
            need(&t, 2, "expect_missing <name>")?;
            let (_, id) = lookup(windows, t[1])?;
            match get_hwnd(id) {
                Ok(_) => Err(format!("window '{}' still exists", t[1])),
                Err(_) => Ok(format!("window '{}' is gone", t[1])),
            }
        }
        "expect_alpha" => {
            need(&t, 3, "expect_alpha <name> 0..255")?;
            let (_, id) = lookup(windows, t[1])?;
            let expected: u8 = t[2]
                .parse()
                .map_err(|_| format!("alpha must be 0..255, got '{}'", t[2]))?;
            let actual = read_alpha(id)?;
            if actual == expected {
                Ok(format!("window '{}' alpha readback = {actual}", t[1]))
            } else {
                Err(format!(
                    "window '{}' alpha expected {expected}, readback {actual}",
                    t[1]
                ))
            }
        }
        "expect_clickthrough" => {
            need(&t, 3, "expect_clickthrough <name> on|off")?;
            let (_, id) = lookup(windows, t[1])?;
            let expected = parse_on_off(t[2])?;
            let actual = read_click_through(id)?;
            if actual == expected {
                Ok(format!("window '{}' click-through readback = {}", t[1], t[2]))
            } else {
                Err(format!(
                    "window '{}' click-through expected {}, readback {}",
                    t[1],
                    t[2],
                    if actual { "on" } else { "off" }
                ))
            }
        }
        "expect_client_size" => {
            need(&t, 4, "expect_client_size <name> W H")?;
            let (_, id) = lookup(windows, t[1])?;
            let hwnd = get_hwnd(id).map_err(|e| e.to_string())?;
            let mut rect = RECT::default();
            let ok = unsafe { GetClientRect(hwnd, &mut rect).is_ok() };
            if !ok {
                return Err(format!("GetClientRect failed for '{}'", t[1]));
            }
            let (actual_w, actual_h) = (rect.right - rect.left, rect.bottom - rect.top);
            let (expected_w, expected_h) = (parse_i32(t[2], "W")?, parse_i32(t[3], "H")?);
            if actual_w == expected_w && actual_h == expected_h {
                Ok(format!("window '{}' client size readback = {actual_w}x{actual_h}", t[1]))
            } else {
                Err(format!(
                    "window '{}' client size expected {expected_w}x{expected_h}, readback {actual_w}x{actual_h}",
                    t[1]
                ))
            }
        }
        "expect_position" => {
            need(&t, 4, "expect_position <name> X Y")?;
            let (_, id) = lookup(windows, t[1])?;
            let hwnd = get_hwnd(id).map_err(|e| e.to_string())?;
            let mut rect = RECT::default();
            let ok = unsafe { GetWindowRect(hwnd, &mut rect).is_ok() };
            if !ok {
                return Err(format!("GetWindowRect failed for '{}'", t[1]));
            }
            let (expected_x, expected_y) = (parse_i32(t[2], "X")?, parse_i32(t[3], "Y")?);
            if rect.left == expected_x && rect.top == expected_y {
                Ok(format!("window '{}' position readback = {},{}", t[1], rect.left, rect.top))
            } else {
                Err(format!(
                    "window '{}' position expected {expected_x},{expected_y}, readback {},{}",
                    t[1], rect.left, rect.top
                ))
            }
        }
        other => Err(format!("unknown command '{other}'")),
    }
}

fn parse_on_off(token: &str) -> Result<bool, String> {
    match token {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err(format!("expected on|off, got '{token}'")),
    }
}

fn execute_create(
    t: &[&str],
    windows: &mut HashMap<String, WindowId>,
) -> Result<String, String> {
    need(
        t,
        5,
        "create <name> titled|borderless <W>x<H> <X>,<Y> [shape=rect|ellipse|rounded:R] [alpha=N] [ontop] [clickthrough]",
    )?;
    let name = t[1];
    if windows.contains_key(name) {
        return Err(format!("window name '{name}' already used in this test"));
    }
    let mut options = WindowOptions::default();
    options.title = name.to_string();
    options.style = match t[2] {
        "titled" => WindowStyle::Titled,
        "borderless" => WindowStyle::Borderless,
        other => return Err(format!("style must be titled|borderless, got '{other}'")),
    };
    let (width, height) = parse_pair(t[3], 'x', "size")?;
    let (x, y) = parse_pair(t[4], ',', "position")?;
    options.width = width;
    options.height = height;
    options.x = x;
    options.y = y;

    for option in &t[5..] {
        match *option {
            "ontop" => options.always_on_top = true,
            "clickthrough" => options.click_through = true,
            _ => {
                let (key, value) = option
                    .split_once('=')
                    .ok_or_else(|| format!("unknown create option '{option}'"))?;
                match key {
                    "shape" => {
                        options.shape = match value {
                            "rect" => WindowShape::Rectangle,
                            "ellipse" => WindowShape::Ellipse,
                            _ => {
                                let radius = value
                                    .strip_prefix("rounded:")
                                    .ok_or_else(|| format!("shape must be rect|ellipse|rounded:R, got '{value}'"))?;
                                WindowShape::Rounded {
                                    radius: parse_f32(radius, "rounded radius")?,
                                }
                            }
                        };
                    }
                    "alpha" => {
                        options.alpha = value
                            .parse()
                            .map_err(|_| format!("alpha must be 0..255, got '{value}'"))?;
                    }
                    _ => return Err(format!("unknown create option '{option}'")),
                }
            }
        }
    }

    let id = create_window(&options, Vec::new()).map_err(|e| e.to_string())?;
    windows.insert(name.to_string(), id);
    Ok(format!(
        "created window '{name}' id={} {}x{} at {},{}",
        id.0, width, height, x, y
    ))
}

fn read_alpha(id: WindowId) -> Result<u8, String> {
    let hwnd = get_hwnd(id).map_err(|e| e.to_string())?;
    let mut color = COLORREF(0);
    let mut alpha: u8 = 0;
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
    unsafe {
        GetLayeredWindowAttributes(hwnd, Some(&mut color), Some(&mut alpha), Some(&mut flags))
            .map_err(|e| format!("GetLayeredWindowAttributes failed: {e}"))?;
    }
    Ok(alpha)
}

fn read_click_through(id: WindowId) -> Result<bool, String> {
    let hwnd = get_hwnd(id).map_err(|e| e.to_string())?;
    let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    Ok(ex & WS_EX_TRANSPARENT.0 as isize != 0)
}

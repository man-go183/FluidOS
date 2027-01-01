# FluidOS

A programmable Windows desktop: native Win32 windows driven by JavaScript
experiences, with a launcher, per-experience processes, a built-in editor,
and permission controls.

## Features

- **Native windows** — Direct2D/DirectWrite rendering, custom shapes (rounded,
  ellipse, polygon, SVG path), alpha and click-through, multi-monitor
  placement, DWM materials and shaped acrylic blur on Windows 10/11.
- **JavaScript API** — QuickJS (`rquickjs`) with `Engine.createWindow`,
  drawing, events, timers, storage, `Engine.system.*`, HTTP/WebSocket
  downloads, and inter-experience messaging.
- **Process isolation** — each experience runs in its own
  `fluidos.exe --runtime` process, managed by a supervisor over a named pipe
  with heartbeats, a watchdog, and resource ceilings.
- **Launcher** — native Slint UI, system tray (`Ctrl+Alt+Space`), search,
  drag-and-drop install, paste-JS quick run, zero-experience empty state,
  and per-experience permission chips.
- **Editor** — built-in code editor (WebView2 + Monaco, RichEdit fallback),
  with explicit Save and Restart.
- **Settings** — theme, data folder, autostart, sandbox mode, render and editor
  backends, network ceilings, and per-experience startup marks.

## Getting started

FluidOS runs on **Windows 10/11 (x64)**. Rust is not required to use it.

1. Download the latest build — [`fluidos-build3`](https://github.com/man-go183/FluidOS/actions/runs/53134109980#artifacts)
   (GitHub sign-in required; expires 2027-04-01) — and unzip it.
2. Run `fluidos.exe`. Drop a `.js`/`.mjs` file or an experience folder
   (with `main.js`) onto the launcher, or use the **+** (`.js` file) and
   folder buttons to install and launch it. `fluidos.exe <path>` runs a
   file directly.

**Unsigned build:** `fluidos.exe` is not code-signed, so Windows SmartScreen
may warn before the first run.

Experiences live in `Experiences/`. `settings.json` sits next to the exe;
logs, storage, and permission state live in `data/` next to the exe (both
overridable in Settings or via `FLUIDOS_DATA_DIR`).

## Documentation

- [JavaScript API reference](docs/API_REFERENCE.md)
- [Scripting guide](docs/SCRIPTING_GUIDE.md)
- [Design spec](SPEC.md)

## Repository layout

- `crates/engine-core` — config, settings, errors, logging (no Windows deps).
- `crates/engine-win` — Win32 windowing, Direct2D/DirectWrite, WIC,
  DirectComposition/acrylic, UIA, test runner.
- `crates/engine-script` — QuickJS bridge, `Engine.*` APIs, timers, events,
  storage.
- `crates/engine-host` — the `fluidos` binary: supervisor, Slint launcher,
  editor, runtime, sandbox; UI in `ui/launcher.slint`.
- `assets/` — executable and tray icons, sample image, vendored Monaco editor.
- `config/engine.json` — example config (a missing file is fine).
- `docs/`, `SPEC.md` — documentation and design notes.

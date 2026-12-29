# FluidOS (Programmable Desktop Experience Engine)

Rust + Win32 native engine. **Builds 1–3 are proven working** (native layer →
QuickJS scripting → supervisor/launcher/editor product shell), and the Build 4
core architecture is coded and compiling (latest green Actions run: `#157` on
`08d5e5a`). The launcher is now a native **Slint** UI with a system tray,
scan-filtered permission chips, and an empty state; the legacy canvas launcher
was removed and `engine-host` was split into focused modules. The
full architecture was fixed up front, so later work fills in inside the same
crates instead of forcing recodes. Remaining known/scheduled work is listed
under [Planned builds](#planned-builds).

**Compiling happens on GitHub Actions (manual runs only).** Your PC never
compiles — it only runs the downloaded `.exe`.

## Workspace layout

- `crates/engine-core` — config, settings, errors, logging. No Windows deps.
- `crates/engine-win` — Win32 windows (all HWNDs on the UI thread),
  Direct2D/DirectWrite rendering, WIC images, and the legacy external
  test-file runner (`src/platform/test_runner.rs`) fed by drag-and-drop, plus
  the DirectComposition backend and UIA provider.
- `crates/engine-script` — the JS bridge: QuickJS (`rquickjs`), the public
  `Engine.*` / `Engine.system.*` APIs, storage, timers, input events,
  network/WebSocket, and experience-folder loading.
- `crates/engine-host` — the `fluidos` binary: supervisor + launcher + editor
  (default mode) and the per-experience runtime mode (`--runtime`), split into
  `main.rs`, `supervisor.rs`, `launcher_ui.rs`, `process.rs`, `runtime.rs`,
  `editor.rs`, `util.rs`, `sandbox.rs`, `diagnostics.rs`, `ix.rs`, `webedit.rs`;
  the launcher UI lives in `ui/launcher.slint` with `ui/icons/` and
  `ui/logo-f.*`. `build.rs` embeds `assets/fluidos.ico` on Windows.
- `config/engine.json` — example config; a missing `engine.json` also works.
- `assets/test.jpg` — image asset usable by JS experiences.
- `assets/monaco/` — vendored Monaco editor for the built-in editor
  (mapped to `https://fluidos.local/` in WebView2).
- `assets/fluidos-tray.png` — icon for the native Slint tray (`FluidOSTray`).
- `docs/API_REFERENCE.md`, `docs/SCRIPTING_GUIDE.md`, `SPEC.md` — reference docs.
- `github-workflows/build.yml` — copy of the manual GitHub Actions workflow.
  On GitHub the live copy must sit at **`.github/workflows/build.yml`**.

## How to build & test (GitHub Actions — manual)

1. Push this folder's contents to the GitHub repo root, with the workflow
   file placed at `.github/workflows/build.yml`.
2. In the repo's **Actions** tab, select **Build FluidOS (manual)**
   → **Run workflow**. Nothing runs automatically on push.
3. The Windows runner installs Rust/MSVC, runs `cargo test --workspace`,
   builds the release exe, and uploads artifact **`fluidos-build3`**
   (exe + `assets/` incl. Monaco + this README + an empty `Experiences/`
   folder). Test/experience scripts are **not** shipped in the artifact —
   they are supplied separately.
4. If the run fails, paste the Actions log. If it passes, download the
   artifact zip and unzip it on your PC.

## Build 1 test (legacy record)

Build 1 is proven (a full PASS run is on record); the test script itself is
supplied separately and is not shipped. For reference, drag-and-drop runner
format (one operation per line, `#` = comment):

```text
create <name> titled|borderless <W>x<H> <X>,<Y> [shape=rect|ellipse|rounded:R] [alpha=N] [ontop] [clickthrough]
clear|fill_rect|fill_rounded|fill_ellipse <name> ... #RRGGBB
text <name> X Y W H SIZE #RRGGBB words here
image <name> PATH X Y W H [opacity]
set_alpha|set_clickthrough|move|resize|close|wait ...
expect_exists|expect_missing|expect_alpha|expect_client_size|expect_position ...
log free text
```

Unknown/malformed lines are logged `FAIL` with the line number and the run
continues; the log ends with `SUMMARY passed=N failed=M`. Legacy `.txt`
tests still work through the Build 1 runner (drag onto the host window, or
**F2** for a native file picker).

## Build 2: JavaScript experiences

Run the exe, then **drag a `.js` file or an experience folder** onto the host
window (or launch `fluidos.exe <path>` / `--experience <path>`). A folder is
an experience: `experience.json` (`name`, `main`/`entry`/`script`, defaults
`main.js`) + entry script + assets; relative asset paths resolve inside the
folder (single `.js`: next to the file). Re-dropping replaces the running
script.

Core JS API (`await` is supported at top level):

```js
const w = await Engine.createWindow({
  title: "Notes", x: 80, y: 80, width: 720, height: 440,
  style: "titled",          // or "borderless"
  shape: "rounded", radius: 18,   // or "rect" | "ellipse"
  // custom polygon mask (normalized 0..=1 points): shape: "custom", points: [[0,0.15],[1,0.15],[1,0.85],[0,0.85]]
  // straight-segment + curve SVG path mask: shape: "svg", path: "M0 20 L100 0 L100 100 L0 100 Z", viewBox: [100, 100]
  //   (M L H V C Q S Z supported, curves flattened; A arcs rejected. Without viewBox the path is fitted to its bounding box.)
  alpha: 255, alwaysOnTop: false, clickThrough: false,
});
w.clear("#18242E");
w.fillRect(x, y, w, h, "#FF7A1A");
w.fillRoundedRect(x, y, w, h, radius, "#14B8A6");
w.fillEllipse(cx, cy, rx, ry, "#FFFFFF");
w.text("Hello", x, y, 24, "#FFFFFF");        // size, color; width optional 6th arg
w.image("assets/test.jpg", x, y, w, h, 1.0); // opacity optional
w.setAlpha(150); w.setClickThrough(true); w.setAlwaysOnTop(true);
w.setPosition(x, y); w.setSize(w, h); w.close();
w.setShape("rounded", { radius: 12 }); // re-mask at runtime: rect|rounded|ellipse|custom|svg; resize keeps the shape
w.setBackdrop("acrylic"); // DWM system backdrop: auto|none|mica|acrylic|tabbed (visible through alpha=0 pixels; colors accept #AARRGGBB)
w.setBackdrop("acrylic", { tint: "#0A0A0E", opacity: 0.45, blur: 16 }); // style knobs: tint/opacity live, blur rebuilds (shaped windows only)
w.setVisible(false); w.hide(); w.show();   // independent visibility (hidden window still exists; see lifecycle)
w.getState();            // {id,x,y,width,height,alpha,clickThrough,alwaysOnTop} | null
Engine.closeWindow(w); Engine.getWindowState(w);
// Inter-experience messaging (needs the Messaging toggle in the launcher; supervisor-brokered):
Engine.send("other-experience", { any: "json" });        // to all running instances of that folder; mailboxed if stopped (cap 100)
Engine.broadcast({ hello: "all" });                      // to every other running experience (never mailboxed)
await Engine.request("other-experience", { q: 1 }, 8000); // first responder wins; rejects on timeout (default 10s) / errors
Engine.onMessage((data, from, at) => {});                // from/at stamped by supervisor; held until handler registers
Engine.onRequest((data, from) => valueOrPromise);        // return value (or resolved promise) becomes the reply
await Engine.listExperiences();                          // [{name, instance, running, headless}]
Engine.selfName();                                       // this experience's folder name
// Placement extras on createWindow: monitor: 1 (index into Engine.system.displays()
// order) or "primary" — given x/y are relative to that monitor, omitted axes center.
// Anchored popup: anchor: other.getState(), placement: "below"|"above"|"left"|"right", offsetX/offsetY gaps.
Engine.log("...");       // also console.log/warn/error -> experience log
Engine.onEvent((ev) => {});                 // ev: {type,windowId,x,y,button,keyCode,char}
w.onMouseDown((ev) => {});                  // also onMouseUp/onMouseMove/onMouseDoubleClick/onKeyDown/onKeyUp/onEvent
w.registerHotKey("Control+Alt+Shift", "K", (ev) => {}); // needs hotkeys toggle; ev.keyCode = id
w.unregisterHotKey(id);
Engine.storage.set("k", "v"); Engine.storage.get("k"); // string store, persists in data/<experience>/storage.json next to the exe
setTimeout(fn, ms); setInterval(fn, ms); clearTimeout(id); clearInterval(id);
```

Esc is a normal key event for the experience to handle — the engine never
force-closes on Esc. A script error is logged; the host stays alive.

## Build 3 — product shell (supervisor, launcher, editor, permissions)

Running `fluidos.exe` with no arguments starts the **supervisor**: a launcher
window lists experiences found in the `Experiences` folder next to the exe
(folders containing `experience.json` and/or `main.js`, plus loose `.js`
files). Each experience runs in its **own runtime process**
(`fluidos.exe --runtime <path> --pipe <name>`); the supervisor spawns and
stops them (Launch/Stop buttons, double-click a row, or drag a folder/`.js`
onto the launcher).

**Dropping installs**: a dropped folder is copied to `Experiences/<name>/`
and a dropped single `.js` becomes `Experiences/<stem>/main.js`; the
installed copy is listed, selected, and launched (manual placement in
`Experiences/` also works and launches in place). `experience.json` is
optional — it only overrides the experience name and entry file (defaults:
folder/file name and `main.js`).

Supervisor ↔ runtime communicate over a named pipe (heartbeat `PONG`s +
lifecycle); each runtime's stdout/stderr is captured to
`data/<experience>/supervisor.log`. If the supervisor exits it stops all
runtimes; if the supervisor dies unexpectedly, runtimes notice the broken
pipe and exit (no orphans). There is no console window in normal use (GUI
subsystem exe): the supervisor's own log lines go to `data/supervisor.log`.

- **Launcher extras:** a native Slint launcher (`crates/engine-host/ui/launcher.slint`,
  theme-aware palette, SVG icon tiles). Header buttons Refresh / New / Delete
  (delete is two-click to confirm and refuses while running), a search box
  filtering the list, scrolling for long lists, recently-used experiences
  first, and paste-JS quick-run (paste code at the bottom: Run in place, or
  Save-as under the search-box name). **Empty state:** when there are no
  experiences, the Experiences view shows a centered "No experiences yet"
  page with an "Add experience" button and drop-for-file/folder hint. The
  system tray uses Slint's `SystemTrayIcon`: closing the launcher hides it to
  the tray instead of exiting, left-click opens the launcher, right-click shows
  a popup menu (Open FluidOS / Exit FluidOS), and `Ctrl+Alt+Space` toggles
  visibility. Experiences and the supervisor keep running while hidden.
- **Editor:** *Edit* on a folder experience opens the built-in editor
  (file list + code text area with syntax highlighting and a console pane
  showing the tail of the experience log). **Save writes the file; Restart
  stops the running experience and starts it again from the saved files** —
  saving never reloads anything by itself. The editor can also create,
  rename, and delete the experience's root-level files.
- **Legacy direct mode still works:** `fluidos.exe <path-to.js-or-folder>`
  runs the experience in-process (Build 2 behaviour, old host window).

## Experience lifecycle (headless stay-alive)

By default, closing an experience's **last window** ends its runtime process.
An experience can instead ask to **stay alive headless** — keep running with
zero windows (timers, network, polling, file watches keep working) until the
launcher's Stop or an explicit exit.

```js
Engine.setAlive(true);                       // declaration (see below)
Engine.onLastWindowClosed(() => true);       // return true = stay alive headless
setInterval(() => { /* heartbeat/timer work continues headless */ }, 2000);
```

Rules:

- **Three things must all agree to stay headless:** the experience declared
  `Engine.setAlive(true)`, the launcher's **Headless** permission chip is
  effectively on, and the `onLastWindowClosed` callback returns exactly
  `true`. Silence (no callback), a non-`true` return, or a **throwing**
  callback all mean **stop**.
- **Declaration** is an actual `Engine.setAlive(true)` call in the entry
  script. The host statically scans the entry for `Engine.setAlive` to set
  the Headless chip's default: declared ⇒ chip defaults **ON** (unless the
  user turned it off). The scan is only a default — runtime gating is the
  enforcement, and the callback backstop means a stray mention in a comment
  can't keep anything alive by itself.
- **Effective Headless state** = explicit deny in
  `data/<experience>/permissions.json` (`"denies"`) overrides everything;
  else an explicit grant; else the scan default. The chip always reflects
  this effective state, and toggling it persists grant/deny.
- **"Last window" means zero *existing* windows.** A hidden-but-existing
  window means the experience is still windowed, not headless. The decision
  is re-asked each time the count returns to zero (headless experiences can
  open a window again and get asked again when it closes).
- While staying headless, the runtime keeps heartbeating to the supervisor,
  and the launcher row shows a `· headless` marker. Stop remains available
  for every running experience. There are no idle timeouts — the heartbeat
  is the liveness proof.
- Status: runtime-proven (last window closes, callback votes stay, JS
  timers keep running headless). See [Permissions](#permissions) for the
  launcher's chip scan-filter.

## Network API (`Engine.*`, toggle: network)

All four APIs require the **network** permission chip; `download` additionally
requires writes to be allowed (in sandbox-off mode that means the **Write
files** chip must be on). URLs are `http://`/`https://` (WebSocket also
accepts `ws://`/`wss://`). All reads are fail-closed against the byte caps
below: exceeding a cap errors (and deletes any partial download file).

```js
// Buffered fetch — whole body in memory.
const r = await Engine.fetch("https://example.com/data.txt", {
  method: "POST",                       // GET (default) | POST | PUT | PATCH | DELETE | HEAD
  headers: { "Content-Type": "application/json" },
  body: "{\"hello\":1}",                // string or Uint8Array/byte array
  proxy: true,                          // use the system proxy
  timeoutMs: 30000,                     // 0..600000
});
// r = { status, ok, text, bytes }       // ok = 200..399; bytes is a Uint8Array

// Chunked streaming — callback per chunk, nothing buffered whole.
const s = await Engine.fetchStream("https://example.com/big", {
  onChunk: (bytes, totalSeen) => {},    // bytes: Uint8Array chunk; totalSeen: running total
  // same method/headers/body/proxy/timeoutMs options as fetch
});
// s = { status, ok, total }

// Stream-to-disk download into the experience data folder.
const d = await Engine.download("https://example.com/file.zip", "files/file.zip");
// d = { status, ok, path, bytesWritten }
// Destination must be a relative path inside data/<experience>/;
// ".."/absolute escapes are rejected. Parent folders are created.

// WebSocket (WinHTTP upgrade). Receiving is poll-based; a dedicated
// receiver thread reassembles fragments and enforces poll timeouts.
const ws = Engine.webSocket("wss://echo.example.com/", {
  timeoutMs: 15000,                     // upgrade timeout (default 15000)
  protocols: ["chat"],                  // optional subprotocol list
});
ws.send("hello");                       // string = text frame; Uint8Array = binary frame
const msg = ws.poll(1000);              // wait up to timeoutMs (default 1000, max 600000):
//   { type: "text", text } | { type: "binary", bytes } | { type: "close" } | null (timeout)
ws.close();                             // -> true if the socket existed
```

**Caps.** Three byte caps, all in MiB: `fetch_mb` (one buffered `fetch`
response — also the max single WebSocket message), `download_mb` (one
download file), `stream_mb` (total bytes of one `fetchStream` response).
Defaults: fetch **10**, download **1024**, stream **1024**. Global ceilings
live in `settings.json` next to the exe (`fetch_mb` / `download_mb` /
`stream_mb`); a per-experience operative cap can be set lower via
`"limits": {"fetch_mb": …, "download_mb": …, "stream_mb": …}` in that
experience's `permissions.json`. **Effective cap = min(per-experience cap or
default, global ceiling).**

Status: runtime-proven (full pass: all methods/body kinds, streaming,
content-verified downloads, both cap directions, permission and write gates,
WebSocket echo/poll-timeout/fragment reassembly).

## Permissions

One toggle per capability **per experience**, flipped in the launcher
(select the experience, click its toggle chips under the list; persisted per
experience in `data/<experience>/permissions.json`). A capability runs only
while its toggle is on; off = JS error. There is no manifest declaration and
no runtime prompt — the launcher toggles are the single source of truth, the
same for folder experiences and single `.js` files. (Headless is the one
special case: see [lifecycle](#experience-lifecycle-headless-stay-alive).)

Capabilities (20 toggles): `battery`, `volume`, `media`, `clipboard`,
`stats`, `notify`, `screenshot`, `shell`, `network`, `display`, `windows`,
`processes`, `files`, `registry`, `hotkeys`, `brightness`, `wifi`, `devices`,
`headless`, `messaging`.

By default the launcher shows only the chips for capabilities requested by
the selected experience's entry script (static scan, including `Engine.system`
aliases such as `const S = Engine.system`), plus the always-visible Sandbox
chip. **Show all** reveals every chip for dynamically-dispatched APIs. The
scan is a display filter only — runtime gating is the enforcement — and chip
widths stay constant when toggled so neighboring chips never shift.

Plus two chips on the Permissions header row: **Sandbox** (per experience,
default ON; OFF launches unsandboxed with a full-user token — confirmation
required, Job limits still applied) and **Write files** (pill shown only
while the sandbox is off, reset OFF every time the sandbox is turned off;
while the sandbox is off, `writeFile`/`registryWriteString`/`download` are
blocked until Write is on; `storage.*` writes are unaffected in every mode).

## System APIs (`Engine.system.*`, all permission-gated)

```js
Engine.system.battery();        // {percent: number|null, charging, acOnline, saver}
Engine.system.volume();         // 0..1 master volume
Engine.system.setVolume(0.5);
Engine.system.volumeUp(); Engine.system.volumeDown(); Engine.system.mute();
Engine.system.mediaPlayPause(); Engine.system.mediaNext();
Engine.system.mediaPrevious(); Engine.system.mediaStop();
Engine.system.clipboardGet();   // string | null
Engine.system.clipboardSet("text");
Engine.system.cpu();            // percent 0..100 (since previous call)
Engine.system.memory();         // {totalMB, availableMB, loadPercent}
Engine.system.disk();           // {freeMB, totalMB} for C:\ (path optional)
Engine.system.uptimeSeconds();  // seconds since boot
Engine.system.cpuCount();       // logical processors
Engine.system.osVersion();      // "10.0.22631 ..."
Engine.system.computerName(); Engine.system.userName();
Engine.system.env("PATH");      // string | null
Engine.system.isElevated();     // admin token?
Engine.system.drives();         // ["C: fixed", ...]
Engine.system.gpu();            // {name, dedicatedMB}
Engine.system.outputDevices();  // audio endpoint ids
Engine.system.inputDevices();
Engine.system.defaultOutput();  // default output device id
Engine.system.network();        // {ipv4:[...], wifi:bool, ethernet:bool}
Engine.system.displays();       // [{name, primary, x, y, width, height, dpi}]
Engine.system.screen();         // {width, height} primary
Engine.system.listWindows();    // visible top-level window titles
Engine.system.processes();      // {count, names:[...]}
Engine.system.notify("Title", "Body");
Engine.system.screenshot();     // saves BMP next to the script, returns its path
Engine.system.openUrl("https://example.com");
Engine.system.openPath("C:\\some\\path");
// Batch 2 additions (all permission-gated):
const r = await Engine.fetch("https://example.com/data.txt"); // see Network API above — toggle: network
Engine.system.readFile("notes/hello.txt");        // toggle: files (paths stay inside the experience folder)
Engine.system.writeFile("notes/hello.txt", "text");
Engine.system.fileExists("notes/hello.txt");      // true | false
Engine.system.listFiles("notes");                 // ["a.txt", "sub/"]
Engine.system.watchFolder("notes", (events) => {}); // ["added:name", "modified:name", ...]
Engine.system.playAudio("click.mp3");             // toggle: media (MCI playback)
Engine.system.stopAudio();
Engine.system.mediaSession();                     // {available, playing, status, title, artist}
Engine.system.toast("Title", "Body");             // WinRT toast — toggle: notify
Engine.system.registryRead("HKCU", "Software\\MyApp", "Name"); // toggle: registry (REG_SZ/REG_DWORD)
Engine.system.registryWriteString("HKCU", "Software\\MyApp", "Name", "value");
Engine.system.wifi();                             // {ssid, profile, signal, connected} — toggle: wifi
Engine.system.wifiConnect("MyWiFi", "password");  // password optional
Engine.system.brightness();                       // 0..100 — toggle: brightness
Engine.system.setBrightness(60);
Engine.system.focusWindow("Notepad");             // exact top-level window title — toggle: windows
Engine.system.closeAppWindow("Notepad");
Engine.system.killProcess("notepad.exe");         // exact exe name — toggle: processes
Engine.system.screenshotRegion(0, 0, 800, 600);   // toggle: screenshot
Engine.system.clipboardFormats();                 // ["CF_UNICODETEXT", ...] — toggle: clipboard
Engine.system.clipboardFiles();                   // copied file paths
Engine.system.printers();                         // installed printer names — toggle: devices
Engine.system.bluetoothDevices();                 // remembered/known Bluetooth device names
const hotkeyId = w.registerHotKey("Control+Alt+Shift", "K", (ev) => {}); // toggle: hotkeys; keyCode = id
w.unregisterHotKey(hotkeyId);
```

`Engine.fetch`/`fetchStream`/`download`/`webSocket` share the `network`
toggle; `playAudio`/`stopAudio`/`mediaSession` share `media`; the
editor/launcher shell has no `Engine.system` counterpart. The harder families
(brightness, media sessions, Wi-Fi, controlling other apps, registry,
hotkeys, file watching, toasts, screenshot regions, clipboard formats,
printer/Bluetooth enumeration) are implemented behind those toggles; only
default audio-output device switching has no API yet (it needs an
undocumented COM interface).

## Settings & theme

`settings.json` next to the exe (edited via the launcher's Settings panel):
data-folder override (applies next start), autostart-at-login (HKCU Run,
launches hidden in tray via `--autostart`), language Auto (follows Windows) /
English (strings in `engine-core::settings::ui_string`), render backend,
sandbox mode, editor backend, **theme** (`system` follows Windows light/dark,
or manual `dark`/`light` — drives launcher and editor chrome; experiences
keep their own colors), and the network cap ceilings (`fetch_mb`,
`download_mb`, `stream_mb`). Per-experience **Launch at startup** mark
(default OFF, explicit only — recents never auto-launch) sits beside the
permission chips.

## Docs

- [`docs/API_REFERENCE.md`](docs/API_REFERENCE.md) (full JS API +
  capability/toggle table) and [`docs/SCRIPTING_GUIDE.md`](docs/SCRIPTING_GUIDE.md)
  (writing, running, and debugging experiences).

## Planned builds

1. **Native layer (done, proven)** — windows + rendering + external test runner.
2. **Scripting layer (done, proven)** — QuickJS, public `Engine.*` API,
   experiences + storage (single-process). The JS input port replaces the
   text test-file parser; native APIs underneath stay.
3. **Product shell (done, proven)** — supervisor/process-per-experience +
   named-pipe IPC, launcher (search, recents, tray, paste-JS quick-run,
   create/delete), built-in editor (explicit Save; Restart applies saved
   files; highlighting + console pane), permissions (20 toggles incl.
   Headless), `Engine.system.*`, DPI-aware rendering, log rotation,
   resource-limited runtimes (job objects, JS deadline, heartbeat watchdog
   kill), authenticated IPC, exe icon, releases.
   Also in this build, runtime-proven: the **network extension**
   (`fetchStream`, `download`, WebSocket `send`/`poll`, byte caps).
4. **Core architecture & settings** (coded and compiling in current builds;
   individual runtime verification ongoing):
   - **Settings panel** (launcher header → Settings): data-folder override,
     autostart toggle, language, render backend, sandbox mode, editor
     backend, theme, network ceilings — each classified app-wide vs
     per-experience.
   - **Profiling** in the launcher panel + logs only (never on experience
     windows): per-experience CPU % (of one core), working/private memory,
     frame ms + fps, JS handler last/max ms, slow-JS (>100 ms) warnings in
     the experience log.
   - **Diagnostics:** auto-captured on hang (30 s no heartbeat) and nonzero
     exit to `data/diagnostics/`; manual bundle export contains versions,
     settings snapshot, permissions, process/heartbeat state and
     system/display info — no log tails, no user file contents. Log tails
     export as a separate file/button.
   - **Sandbox:** runtimes spawn suspended under a restricted LUA token with
     Low integrity (private data folder labelled Low), placed in their Job
     Object (1 process / 1 GiB / kill-on-close / CPU-rate hard cap) *before*
     resuming; any failure falls back loudly to a Job-only spawn unless
     Settings → Sandbox fail-closed is ON (then the launch is refused).
     Per-experience CPU (0.5–4 cores) and disk-data (64 MiB–1 GiB) quotas
     are preset cycles clamped by Settings ceilings — no free numeric
     entry anywhere; `storage.set` rejects over-quota writes. Sensitive
     API calls leave an `AUDIT` line in the experience log. Full
     AppContainer tokens are **not** done: token creation would need
     `CreateAppContainerToken`, which is not a documented export and is
     absent from windows 0.58.
   - **Rendering backend:** DirectComposition + DXGI swap chain behind
     `FLUIDOS_RENDER_BACKEND=dcomp` / Settings (D3D11 device → swap chain →
     DComp visual → D2D DXGI-surface target), with automatic HWND fallback
     per window on any failure. This is now the default backend.
   - **Accessibility:** retained element model (window root + Text/Image
     elements from draw commands) exposed through a manual-COM UIA provider
     (`IRawElementProviderSimple/Fragment/FragmentRoot`: Name, ControlType,
     bounds, runtime ids, point hit-testing). Disable with `FLUIDOS_UIA=0`.
   - **Editor:** WebView2 + vendored Monaco (`assets/monaco/`, mapped to
     `https://fluidos.local/`) with live content sync; RichEdit remains the
     automatic fallback when WebView2 or the assets are missing. Force with
     `FLUIDOS_EDITOR=richedit`.
   - **Experience lifecycle / headless** (`Engine.setAlive` +
     `Engine.onLastWindowClosed`, Headless chip, launcher `· headless`
     marker) — implemented and runtime-proven (see
     [lifecycle section](#experience-lifecycle-headless-stay-alive)).
   - **Shapes expansion:** custom polygon masks (`points`), SVG path masks
     (`path` + optional `viewBox`; M/L/H/V/C/Q/S/Z with curve flattening) and
     runtime `w.setShape(...)` are runtime-proven; independent visibility
     (`w.show()/hide()/setVisible()`), multi-monitor placement (`monitor`
     index/"primary"), anchored popup placement (`anchor` rect +
     `placement` + offsets) and SVG curve flattening are implemented in
     this build, awaiting verification. DWM backdrop (`backdrop` option /
     `w.setBackdrop("mica"|"acrylic"|"tabbed"|"none"|"auto")` via
     `DWMWA_SYSTEMBACKDROP_TYPE`, visible through `#AARRGGBB` transparent
     pixels) is implemented behind a probe: whether it shows under our
     region/layered window model is being verified empirically — if DWM
     ignores it there, backdrop windows will need a non-region,
     non-layered mode. Still deferred: flexible interaction modes (needs
     definition) and SVG arc (A) commands.
   - **Slint launcher (implemented):** `ui/launcher.slint` replaced the legacy
     canvas launcher (canvas code removed), with a theme-aware palette, Slint
     `SystemTrayIcon` + popup menu, `Ctrl+Alt+Space`, chip scan-filter, and
     the zero-experience empty state. `engine-host` was modularized into
     focused components. The launcher theme live-switch repaint lag
     (editor side is fixed; launcher chrome briefly lags on theme change)
     remains a polish item.
   - Optional extras: default audio-output device switching (needs an
     undocumented COM interface). Still not done: AppContainer tokens
     (above), device switching, and the distribution work (untouched by
     design).

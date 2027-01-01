# FluidOS Scripting Guide

How to write, run, and debug a FluidOS experience. API details:
[API_REFERENCE.md](API_REFERENCE.md).

## What an experience is

An experience is JavaScript running in its own process, drawing native
windows with the `Engine` API. Two forms:

1. **Folder experience** (the normal form — gets the editor, assets,
   storage, and permissions):

   ```
   Experiences/<my-widget>/
      main.js            <- entry point
      assets/pic.png     <- relative paths resolve inside this folder
   ```

   The folder name is the experience name and `main.js` is the entry point.

2. **Single `.js` / `.mjs` file** — quick tests. Its name is the file stem; relative
   assets resolve next to the file.

## Getting an experience into FluidOS

- **Drop it**: drag a `.js`/`.mjs` file or an experience folder (with
  `main.js`) onto the launcher window (or the exe), or use the **Add .js
  file** / **Add folder** buttons. This *installs* it: a folder is copied to
  `Experiences/<name>/`, a single `.js` becomes `Experiences/<stem>/main.js`.
  Other single files are rejected. It is then listed, selected, and launched.
- **Place it manually**: put the folder (or a lone `.js`) into the
  `Experiences` folder next to `fluidos.exe`, then press **Refresh** in the
  launcher header (or restart the launcher).
- **Paste-JS quick run**: paste code into the box at the bottom of the
  launcher. **Run** executes it in place (stored under
  `data/quickrun/pasted.js`); **Save-as** installs it as an experience
  named by the search box text (or `pasted-experience`).

## Permissions

System capabilities are off until you turn them on: select the experience
in the launcher and click the toggle chips under the list. Toggles persist
per experience in `data/<experience>/permissions.json` and apply equally
to folder and single-file experiences. Calling a gated API with its
toggle off throws an error naming the capability — that's the signal to
flip the toggle, not a bug. Two header-row chips sit beside Permissions:
**Sandbox** (ON by default; OFF runs the experience unsandboxed with full
user access — for your own trusted scripts, e.g. cross-app window focus)
and **Write files** (pill shown only while the sandbox is off, reset OFF
every time the sandbox is turned off; while the sandbox is off, file and
registry writes are blocked until it is on).

By default the launcher shows only chips for APIs used by the selected
entry script (plus Sandbox); click **Show all** to see the rest. The scan
only filters which chips are displayed — the toggle state is what enforces
access. There are 20 toggles in total, including **Headless** and
**Messaging** (see [API_REFERENCE.md](API_REFERENCE.md#permissions-capability-toggles)).

## Writing code

Top-level `await` and `setTimeout`/`setInterval` work. Timers and event
handlers run on the experience's UI thread; a handler that blocks for
more than ~10 seconds is interrupted by the engine's JS deadline, and a
runtime that stops answering heartbeats is killed by the supervisor after
30 s — keep handlers short and defer heavy work.

Minimal example:

```js
const w = await Engine.createWindow({
  title: "Hello", x: 120, y: 120, width: 420, height: 260,
  style: "titled", shape: "rounded", radius: 16,
});
w.clear("#18242E");
w.fillRoundedRect(24, 24, 372, 64, 12, "#14B8A6");
w.text("Hello from FluidOS", 40, 44, 22, "#FFFFFF");
w.image("assets/pic.png", 24, 104, 200, 120);

w.onKeyDown((ev) => {
  if (ev.keyCode === 27) w.close();        // Esc: your code decides
});
Engine.onEvent((ev) => Engine.log("event", ev.type, ev.windowId));
```

Notes:

- Window shapes (`shape` / `w.setShape`) shape the OS window itself;
  `w.setShape(kind[, opts][, durationMs[, easing]])` animates between any
  two shapes over `durationMs` (0 = instant). See the API reference.
  Example: `w.setShape("corners", { topLeft: 40, topRight: 8, bottomRight: 40, bottomLeft: 8 })`
  then `w.setShape("ellipse", 600, "easeInOut")` to morph it into an ellipse.
- For a custom header on a `style: "borderless"` window, call `w.startDrag()`
  from a `mouseDown` handler inside the header area to let Windows move the
  window natively until the mouse is released.

- Closing an experience's **last visible window ends its process**.
  Experiences that need to live without windows (watchers, timers) should
  keep a hidden window or simply not create windows at all — a script
  that never creates a window keeps running until stopped or it errors.
  To stay alive after the last window closes, call `Engine.setAlive(true)`
  and `Engine.onLastWindowClosed(() => true)` and turn on the **Headless**
  toggle; see [Lifecycle](API_REFERENCE.md#lifecycle).
- **Redrawing is immediate**: draw calls queue and paint on the next
  repaint. For animation, redraw on a timer tick.
- **Storage** (`Engine.storage`) is per-experience and persists across
  launches (`data/<experience>/storage.json`). Values are strings.
- **Files**: `Engine.system` file APIs (`readFile`, `writeFile`, `readBytes`,
  `writeBytes`, `deleteFile`, `copyFile`, `moveFile`/`renameFile`,
  `createFolder`, `deleteFolder`, `fileInfo`, `fileExists`, `listFiles`,
  `watchFolder`) only see paths *inside* the experience folder — absolute
  paths and `..` are rejected, and writes need the Write toggle while the
  sandbox is off. `listFiles(dir, true)` walks recursively.
- **Apps**: `openApp(nameOrPath[, args])`, `openWith(app, file)`, `findApp(name)`
  and `listInstalledApps()` are under the **Open apps & links** (`shell`) toggle.
- **Watching files**: `watchFolder("notes", (events) => …)` delivers
  `"added:name"` / `"removed:name"` / `"modified:name"` /
  `"renamed-from:name"` / `"renamed-to:name"` batches on the next tick.

## Running and restarting

- **Launch/Stop** in the launcher, or double-click a row.
- **Editor**: select the experience → *Edit*. **Save** writes the file
  only. **Restart with saved files** stops the experience and starts it
  again from what's on disk — saving never reloads anything by itself.
  The editor also creates/renames/deletes root-level files and shows a
  console pane with the tail of the experience log.
- **Launcher lifetime**: closing the launcher hides it to the tray
  (experiences keep running). Tray icon: left-click opens the launcher,
  right-click shows a menu (Open FluidOS / Exit FluidOS; Exit stops
  everything). `Ctrl+Alt+Space` toggles the launcher.

## Debugging

There is no console window. Logs go to files next to the exe:

| File | Contents |
|---|---|
| `data/supervisor.log` | launcher/supervisor's own log |
| `data/<experience>/supervisor.log` | everything the experience prints (`console.log/warn/error`, `Engine.log`), errors, and lifecycle lines |

Logs rotate at 1 MiB (previous copy kept as `.log.1`). The editor's
console pane shows the last lines of the experience log live. In direct
mode (`fluidos.exe <path>`) output goes to the terminal instead.

Common failures and what they mean:

- *"permission '…' is turned off"* — flip that toggle in the launcher.
- *Launcher says "already running"* — the experience process is alive;
  Stop it first (re-dropping files while running updates the installed
  copy but does not restart it).
- *Window closed by itself* — the script called `close()` on its last
  visible window, or threw an uncaught error (check the log's
  `JS exception:` line).
- *Status shows "not responding"* — the script is blocked (>12 s without
  a heartbeat); the supervisor kills it at 30 s. Find the blocking call
  in the log.
- *Assets not found* — relative paths resolve inside the experience
  folder (or next to a single `.js` file), never relative to the exe or
  the working directory.

## Settings, profiling, sandbox (launcher)

- **Settings** (launcher header button): data-folder override (restart
  to apply), autostart-at-login (starts hidden in the tray), language
  Auto/English (English only today; Auto follows the Windows UI
  language), theme (System/Dark/Light), render backend
  (DirectComposition default vs HWND),
  sandbox mode, and editor backend (WebView2+Monaco vs RichEdit).
  Backend/sandbox/editor changes apply to experiences/editors started
  afterwards.
- **Launch at startup** is per-experience (chip beside Permissions,
  default OFF). Only marked experiences launch at FluidOS start;
  recents only affect list order.
- **Profiling** appears in the launcher (selected experience line +
  row status) and in logs — never overlaid on experience windows:
  CPU % of one core, working/private memory, frame ms/fps, JS
  handler last/max ms. JS dispatches over 100 ms log a
  "slow JS handler" warning.
- **Diagnostics**: auto-captured on hang/nonzero exit under
  `data/diagnostics/`; the manual bundle has versions, settings,
  permissions, process/heartbeat state, system/display info — no log
  tails or user file contents. Log tails export separately.
- **Sandbox**: runtimes start suspended under a restricted LUA token
  at Low integrity (own data folder labelled Low), join their Job
  Object (1 process, 1 GiB, kill-on-close) before resuming. Fallback
  to Job-only spawn is logged per experience. Full AppContainer
  tokens are not implemented (no documented token-creation API in
  windows 0.58).
- **Accessibility**: windows expose a UIA tree (root + text/image
  elements). Set `FLUIDOS_UIA=0` to disable.
- **Editor**: WebView2 + Monaco when available (assets/monaco ships
  in the artifact), RichEdit fallback otherwise. Force RichEdit with
  `FLUIDOS_EDITOR=richedit`.

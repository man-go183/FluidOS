# FluidOS JavaScript API Reference

Version: `Engine.version` → `"build2"` (Build 3 API level).

Conventions used below:

- Calls are synchronous underneath; `await` works on every return value
  (including top-level `await` in the entry script), so scripts written
  against the async style keep working unchanged.
- Every `Engine.system.*` call and `Engine.fetch` is gated by a launcher
  permission toggle. Calling with the toggle off throws:
  `permission '<cap>' is turned off for this experience - enable it in the FluidOS launcher`.
- Colors are `"#RRGGBB"` or `"#AARRGGBB"` strings.
- Events are plain objects:
  `{ type, windowId, x, y, button, keyCode, char }` where `type` is one of
  `mouseDown | mouseUp | mouseMove | mouseDoubleClick | keyDown | keyUp | char | hotkey | trayCallback | appMessage`.
  `keyCode` is the virtual-key code (for `char`, use the `char` field; for
  `hotkey`, `keyCode` carries the id returned by `registerHotKey`).

## Engine (core)

| API | Returns | Notes |
|---|---|---|
| `Engine.version` | string | API version string |
| `Engine.createWindow(opts)` | window handle | `await` friendly. See [Window options](#window-options) |
| `Engine.closeWindow(handleOrId)` | — | |
| `Engine.getWindowState(handleOrId)` | state object \| `null` | |
| `Engine.onEvent(fn)` | — | global handler, receives every event for every window of this experience |
| `Engine.log(...args)` | — | also `console.log/warn/error` → `data/<experience>/supervisor.log` |
| `Engine.setAlive(bool)` | — | declares headless stay-alive; needs Headless chip + `onLastWindowClosed` |
| `Engine.onLastWindowClosed(fn)` | — | return exactly `true` to stay headless; see [Lifecycle](#lifecycle) |
| `Engine.fetch(url[, opts])` | `{ status, ok, text, bytes }` | WinHTTP, http/https; methods, headers, body, proxy, timeoutMs. Toggle: `network` |
| `Engine.fetchStream(url[, opts])` | `{ status, ok, total }` | `onChunk(bytes, totalSeen)` per chunk. Toggle: `network` |
| `Engine.download(url, relPath)` | `{ status, ok, path, bytesWritten }` | into `data/<experience>/`. Toggles: `network`, `files` (when writes are restricted) |
| `Engine.webSocket(url[, opts])` | socket | `send`, `poll(timeoutMs)`, `close`; `protocols`, `timeoutMs`. Toggle: `network` |
| `Engine.send(name, data)` | boolean | supervisor-brokered message to running instances; mailboxed if stopped (cap 100). Toggle: `messaging` |
| `Engine.broadcast(data)` | boolean | to every other running experience (never mailboxed). Toggle: `messaging` |
| `await Engine.request(name, data[, timeoutMs])` | reply | first responder wins; rejects on timeout (default 10s). Toggle: `messaging` |
| `Engine.onMessage((data, from, at) => {})` | — | held until registered. Toggle: `messaging` |
| `Engine.onRequest((data, from) => valueOrPromise)` | — | resolved value is the reply. Toggle: `messaging` |
| `await Engine.listExperiences()` | array | `[{name, instance, running, headless}]` |
| `Engine.selfName()` | string | this experience's folder name |
| `Engine.storage.set(key, value)` | `true` | string store, persisted |
| `Engine.storage.get(key)` | string \| `null` | |
| `Engine.storage.delete(key)` | boolean (existed) | |
| `Engine.storage.keys()` | `string[]` sorted | |
| `Engine.storage.clear()` | — | |
| `setTimeout(fn, ms, ...args)` / `setInterval` / `clearTimeout(id)` / `clearInterval(id)` | timer id | serviced from the message loop |

### Window options

`createWindow(opts)` accepts:

| Option | Details |
|---|---|
| `title`, `x`, `y`, `width`, `height` | `style`: `"titled"` (default) or `"borderless"` |
| `alpha` | `0..255` (default `255`); `< 255` makes a layered window |
| `alwaysOnTop`, `clickThrough`, `visible` | booleans (all default `false` except `visible: true`) |
| `shape` | `"rect"` / `"rounded"` / `"ellipse"` / `"corners"` / `"custom"` / `"svg"`; see [Shapes](#shapes) |
| `radius`, `topLeft`, `topRight`, `bottomRight`, `bottomLeft`, `points`, `path`, `viewBox` | shape parameters; see [Shapes](#shapes) |
| `backdrop` | `"auto"` / `"none"` / `"mica"` / `"acrylic"` / `"tabbed"`; see [Backdrops](#backdrops) |
| `backdropTint`, `backdropOpacity`, `backdropBlur` | shaped-acrylic knobs; see [Backdrops](#backdrops) |
| `monitor` | display index (`Engine.system.displays()` order) or `"primary"`; given `x`/`y` relative to it, omitted axes center |
| `anchor`, `placement`, `offsetX`, `offsetY` | `anchor`: rect (e.g. another `getState()`); `placement`: `below` (default) / `above` / `left` / `right`. Wins over `x`/`y`/`monitor` |
| `transformX`, `transformY`, `transformScale` | DirectComposition visual transform; ignored on the HWND backend |

### Shapes

| `shape` | Extra options | Details |
|---|---|---|
| `rect` / `rectangle` | — | Default; rectangular region. |
| `rounded` | `radius` (px, default **18**; also inline `"rounded:24"`) | Rounded rectangle region. |
| `ellipse` | — | Elliptical region. |
| `corners` | `topLeft`, `topRight`, `bottomRight`, `bottomLeft` (px; shorthands `tl`,`tr`,`br`,`bl`; `radius` sets all four, default **18**) | Independent corner radii. Adjacent radii are scaled down together if they would overlap on an edge. |
| `custom` | `points: [[x,y], …]` (required, normalized `0..=1` fractions of width/height) | Polygon mask; scales with resizes. Fewer than 3 points falls back to a rectangle. |
| `svg` | `path: "M…"` (required), optional `viewBox: [w, h]` | Path flattened to polygon points. Supported: `M L H V C Q S Z` (curves flattened); `A` arcs are rejected. Without `viewBox`, fitted to bounding box. |

Resizing preserves the current shape. Changing shape rebuilds the composition
acrylic clip on acrylic windows (custom polygon clips update in place during
shape animation).

Animating shapes: `w.setShape(kind[, opts][, durationMs[, easing]])` morphs the
window outline between any two shapes over `durationMs` (`opts` may be omitted
or `null` when the shape has no options, e.g.
`w.setShape("ellipse", 700, "easeInOut")`; optional easing:
`"linear"`, `"easeInOut"` (default), `"easeOut"` — same names as element
`animate`). Duration `0` or omitted applies instantly. Shape animation steps
on the same 16 ms timer as retained UI animations; calling `setShape` again
cancels the in-flight morph.

### Backdrops

`backdrop` / `w.setBackdrop(kind[, opts])` accepts `auto | none | mica | acrylic | tabbed`
(aliases `mainwindow` = mica, `transient` = acrylic; default `none`). Materials
are visible through transparent window pixels (`alpha: 0` or `#AARRGGBB` colors).

- **Windows 11:** `DWMWA_SYSTEMBACKDROP_TYPE` sets the material (mica =
  `DWMSBT_MAINWINDOW`, acrylic = `DWMSBT_TRANSIENTWINDOW`, tabbed =
  `DWMSBT_TABBEDWINDOW`, auto = `DWMSBT_AUTO`); tint/blur are OS-controlled.
- **Windows 10:** `DWMWA_SYSTEMBACKDROP_TYPE` is ignored, so all kinds fall
  back to `DwmExtendFrameIntoClientArea`, `DwmEnableBlurBehindWindow`, and
  accent acrylic (`WCA_ACCENT_POLICY`, state 4, default tint `0x99000000`).
- **Shaped acrylic:** `backdrop: "acrylic"` on an opaque (`alpha: 255`),
  non-`clickThrough` window with any shape uses the DirectComposition acrylic
  engine (Direct2D Gaussian blur + tint sprite clipped to the shape); falls
  back to DWM if engine creation fails.

| Knob | `createWindow` / `setBackdrop` | Default | Applies to |
|---|---|---|---|
| Tint color | `backdropTint` / `tint` (`#RRGGBB`) | `#0A0A0E` | Shaped acrylic only; alpha forced opaque |
| Tint strength | `backdropOpacity` / `opacity` (`0..1`) | `0.45` | Shaped acrylic only; updates live |
| Blur radius | `backdropBlur` / `blur` (px, `>= 0`) | `16` | Shaped acrylic only; rebuilds the engine |

`mica` / `tabbed` / `auto`, `alpha < 255`, and click-through windows use DWM
only and ignore these knobs.

### Window handle

| API | Returns | Notes |
|---|---|---|
| `w.id` | number | |
| `w.clear(color)` | — | |
| `w.fillRect(x, y, w, h, color)` | — | |
| `w.fillRoundedRect(x, y, w, h, radius, color)` | — | |
| `w.fillEllipse(cx, cy, rx, ry, color)` | — | |
| `w.text(content, x, y, size, color[, maxWidth])` | — | |
| `w.image(path, x, y, w, h[, opacity])` | — | path resolves inside the experience folder |
| `w.setAlpha(0..255)` | — | |
| `w.setClickThrough(bool)` | — | mouse passes through the window |
| `w.setAlwaysOnTop(bool)` | — | |
| `w.setPosition(x, y)` / `w.setSize(w, h)` | — | |
| `w.startDrag()` | — | Start a native OS window move; call inside a `mouseDown` handler (e.g. to drag a borderless window by a custom header). Ends on mouse release. |
| `w.setShape(kind[, opts[, durationMs[, easing]]])` | — | `rect\|rounded\|ellipse\|corners\|custom\|svg`; `durationMs > 0` morphs; see [Shapes](#shapes) |
| `w.setBackdrop(kind[, opts])` | — | see [Backdrops](#backdrops) |
| `w.setTransform(x, y, scale)` | — | DComp backend only |
| `w.setVisible(bool)` / `w.hide()` / `w.show()` | — | independent visibility (hidden window still exists) |
| `w.close()` | — | closes the window; ends the runtime unless staying headless |
| `w.getState()` | `{id,x,y,width,height,alpha,clickThrough,alwaysOnTop}` \| `null` | |
| `w.onMouseDown(fn)` `w.onMouseUp(fn)` `w.onMouseMove(fn)` `w.onMouseDoubleClick(fn)` `w.onKeyDown(fn)` `w.onKeyUp(fn)` | — | per-window handlers |
| `w.onEvent(fn)` | — | all event types for this window |
| `w.registerHotKey(mods, key, fn)` | hotkey id (number) | `mods`: `+`-joined `Ctrl/Control`, `Alt`, `Shift`, `Win` (or `""`). `key`: single letter/digit, `Space`, `Enter`, `Escape`, `Tab`, `Backspace`, `Delete`, `Insert`, `Home`, `End`, `PageUp`, `PageDown`, `ArrowUp/Down/Left/Right`, `F1`–`F12`. Handler receives a `hotkey` event with `keyCode` = id. Toggle: `hotkeys` |
| `w.unregisterHotKey(id)` | `true` | Toggle: `hotkeys` |

Esc is a normal `keyDown` event (virtual-key code 27). The engine never
force-closes on Esc — handle it in your script if you want Esc to close.

## Lifecycle

By default closing the last **existing** window ends the runtime. To stay
alive with zero windows (timers, network, file watchers) until Stop:

```js
Engine.setAlive(true);
Engine.onLastWindowClosed(() => true);
```

All three must agree: `Engine.setAlive(true)` was called, the **Headless**
toggle is effectively on, and `onLastWindowClosed` returns exactly `true`
(silence, a non-`true` return, or a throw → stop). The decision is re-asked
whenever the window count returns to zero. A running headless experience is
marked `· headless` in the launcher.

## Engine.system

| API | Toggle | Returns |
|---|---|---|
| `battery()` | `battery` | `{ percent: number\|null, charging, acOnline, saver }` (percent `null` when unknown, e.g. desktop/VM) |
| `volume()` | `volume` | master volume 0..1 |
| `setVolume(level)` | `volume` | `true` |
| `volumeUp()` / `volumeDown()` / `mute()` | `volume` | — |
| `outputDevices()` / `inputDevices()` | `volume` | audio endpoint id strings |
| `defaultOutput()` | `volume` | default output endpoint id |
| `mediaPlayPause()` / `mediaNext()` / `mediaPrevious()` / `mediaStop()` | `media` | sends the media keys |
| `playAudio(relPath)` | `media` | `true`; MCI playback inside the experience folder (mp3/wav/…) |
| `stopAudio()` | `media` | boolean |
| `mediaSession()` | `media` | `{ available, playing, status, title, artist }` — current SMTC session; `available:false` when nothing is playing |
| `clipboardGet()` | `clipboard` | text \| `null` |
| `clipboardSet(text)` | `clipboard` | `true` |
| `clipboardFormats()` | `clipboard` | format names on the clipboard, e.g. `["CF_UNICODETEXT", "CF_HDROP"]` |
| `clipboardFiles()` | `clipboard` | copied file paths (`[]` when clipboard holds no files) |
| `cpu()` | `stats` | percent since previous call (first call returns a partial sample) |
| `memory()` | `stats` | `{ totalMB, availableMB, loadPercent }` |
| `disk([path])` | `stats` | `{ freeMB, totalMB }`, default `C:\` |
| `uptimeSeconds()` | `stats` | seconds since boot |
| `cpuCount()` | `stats` | logical processors |
| `osVersion()` | `stats` | e.g. `"10.0.22631"` |
| `computerName()` / `userName()` | `stats` | strings |
| `env(name)` | `stats` | string \| `null` |
| `isElevated()` | `stats` | boolean (admin token) |
| `drives()` | `stats` | `["C: fixed", …]` |
| `gpu()` | `stats` | `{ name, dedicatedMB }` |
| `notify(title, body)` | `notify` | balloon notification, boolean |
| `toast(title, body)` | `notify` | WinRT toast (attributed to FluidOS), boolean — best-effort |
| `screenshot([path])` | `screenshot` | full-screen BMP, returns saved path |
| `screenshotRegion(x, y, w, h[, path])` | `screenshot` | screen-region BMP clamped to the screen, returns saved path |
| `openUrl(url)` | `shell` | boolean (ShellExecute); empty URLs rejected |
| `openPath(path)` | `shell` | boolean (ShellExecute "open"); empty paths rejected |
| `openApp(target[, args])` | `shell` | boolean (ShellExecute "open"); resolves executable names via PATH / Windows folders |
| `openWith(app, file)` | `shell` | boolean (launches `app` with quoted `file` as argument) |
| `findApp(name)` | `shell` | full executable path string \| `null` |
| `listInstalledApps()` | `shell` | `[{name, location, icon}]` from uninstall registry keys + App Paths (max 500) |
| `network()` | `network` | `{ ipv4: [...], wifi: bool, ethernet: bool }` |
| `displays()` | `display` | `[{ name, primary, x, y, width, height, dpi }]` |
| `screen()` | `display` | `{ width, height }` of the primary display |
| `listWindows()` | `windows` | visible top-level window titles (max 64) |
| `focusWindow(title)` | `windows` | exact title match → brings to foreground, boolean |
| `closeAppWindow(title)` | `windows` | exact title match → posts close, boolean |
| `processes()` | `processes` | `{ count, names: [first 24 exe names] }` |
| `killProcess(exeName)` | `processes` | exact exe name (e.g. `"notepad.exe"`) → terminates matches, boolean |
| `readFile(relPath)` | `files` | file text (UTF-8) |
| `writeFile(relPath, text)` | `files` | `true`; creates parent folders |
| `readBytes(relPath)` | `files` | `Uint8Array` |
| `writeBytes(relPath, data)` | `files` | `true`; `data` = string, `Uint8Array`, `ArrayBuffer`, or byte array |
| `deleteFile(relPath)` | `files` | `true` |
| `copyFile(from, to)` | `files` | `true`; creates destination parent folders |
| `moveFile(from, to)` / `renameFile(from, to)` | `files` | `true`; files or empty directories |
| `createFolder(relPath)` | `files` | `true` (creates parents) |
| `deleteFolder(relPath[, recursive])` | `files` | `true`; recursive defaults to `false` (empty folder only) |
| `fileInfo(relPath)` | `files` | `{name, path, isFile, isDir, size, modified}` \| `null` |
| `fileExists(relPath)` | `files` | boolean |
| `listFiles(relPath[, recursive])` | `files` | entry names sorted; directories end with `/`; recursive returns paths relative to `relPath` |
| `watchFolder(relPath, cb)` | `files` | `true`; `cb(events)` on the tick with `["added:name", "removed:name", "modified:name", "renamed-from:name", "renamed-to:name"]` |
| `registryRead(root, path, name)` | `registry` | `REG_SZ` as string, `REG_DWORD` as decimal string; `root` ∈ `HKCU HKLM HKCR HKU HKCC` |
| `registryWriteString(root, path, name, value)` | `registry` | `true`; creates the key if needed |
| `wifi()` | `wifi` | `{ ssid, profile, signal, connected }` for the connected interface (`signal` 0..100) |
| `wifiConnect(ssid[, password])` | `wifi` | `true`; WPA2-PSK profile + connect on the first Wi-Fi interface |
| `brightness()` | `brightness` | 0..100 (throws when the display exposes no brightness control) |
| `setBrightness(level)` | `brightness` | `true` (0..100 clamped) |
| `printers()` | `devices` | installed printer names |
| `bluetoothDevices()` | `devices` | known Bluetooth device names (performs an inquiry, can take a few seconds) |

Not available: switching the **default audio output device** (needs the
undocumented `IPolicyConfig` COM interface — deliberately not exposed).

## Permissions (capability toggles)

20 toggles live in the launcher per experience and persist in
`data/<experience>/permissions.json`, plus header-row chips (see below).
By default the launcher shows only the chips requested by the selected
experience's entry script (static scan, including `Engine.system` aliases
like `const S = Engine.system`), plus the always-visible Sandbox chip;
**Show all** reveals the rest for dynamically-dispatched APIs. The scan is
a display filter only — runtime gating is the enforcement. Chip widths stay
constant when toggled so neighboring chips don't shift.

| Toggle | APIs |
|---|---|
| `battery` | `battery()` |
| `volume` | `volume*`, `outputDevices`, `inputDevices`, `defaultOutput` |
| `media` | media keys, `playAudio`, `stopAudio`, `mediaSession` |
| `clipboard` | `clipboardGet/Set/Formats/Files` |
| `stats` | `cpu`, `memory`, `disk`, `uptimeSeconds`, `cpuCount`, `osVersion`, `computerName`, `userName`, `env`, `isElevated`, `drives`, `gpu` |
| `notify` | `notify`, `toast` |
| `screenshot` | `screenshot`, `screenshotRegion` |
| `shell` | `openUrl`, `openPath`, `openApp`, `openWith`, `findApp`, `listInstalledApps` |
| `network` | `Engine.fetch`, `Engine.fetchStream`, `Engine.download`, `Engine.webSocket`, `network()` |
| `display` | `displays`, `screen` |
| `windows` | `listWindows`, `focusWindow`, `closeAppWindow` |
| `processes` | `processes`, `killProcess` |
| `files` | `readFile`, `writeFile`, `readBytes`, `writeBytes`, `deleteFile`, `copyFile`, `moveFile`, `renameFile`, `createFolder`, `deleteFolder`, `fileInfo`, `fileExists`, `listFiles`, `watchFolder` |
| `registry` | `registryRead`, `registryWriteString` |
| `hotkeys` | `registerHotKey`, `unregisterHotKey` |
| `brightness` | `brightness`, `setBrightness` |
| `wifi` | `wifi`, `wifiConnect` |
| `devices` | `printers`, `bluetoothDevices` |
| `headless` | `Engine.setAlive` / `onLastWindowClosed` stay-alive (see [Lifecycle](#lifecycle)) |
| `messaging` | `Engine.send`, `broadcast`, `request`, `onMessage`, `onRequest` |

| Header chip | Effect |
|---|---|
| Sandbox (per-experience chip) | ON = restricted Low-integrity sandbox (default); OFF = full-user token with Job limits (confirmation required; explicit per-experience choice wins over the Settings default) |
| Write files (shown only while sandbox is OFF; reset OFF on every sandbox ON→OFF transition) | `writeFile`, `registryWriteString`, `download` — only consulted while sandbox is OFF; sandboxed writes and `storage.*` are unaffected |
| CPU (per-experience chip, preset cycle) | Job Object CPU-rate hard cap in cores (0.5/1/2/4); per-experience value clamped by the Settings ceiling (default 2 cores, max 4) |
| Disk data (per-experience chip, preset cycle) | `data/<experience>/` quota (64 MiB/256 MiB/1 GiB presets): `storage.set` rejects over-quota writes, supervisor warns on breach; clamped by the Settings ceiling (default 256 MiB) |
| Sandbox fail-closed (Settings toggle) | ON: a failed sandbox spawn refuses to launch instead of falling back to the weaker Job-only spawn |

Sensitive calls (`clipboardSet`, `screenshot`, `screenshotRegion`, `openUrl`,
`openPath`, `openApp`, `openWith`, `registryWriteString`, `killProcess`,
`writeFile`, `writeBytes`, `deleteFile`, `copyFile`, `moveFile`, `renameFile`,
`createFolder`, `deleteFolder`, `download`)
write an `AUDIT` line (api + experience) to the experience log.

### File management

All file APIs resolve `relPath` inside the experience folder (`scoped_path`):
absolute paths and `..` escapes are rejected. Mutations also obey the
launcher's Write toggle whenever the sandbox is off.

```js
const S = Engine.system;
S.writeBytes("assets/icon.bin", new Uint8Array([1, 2, 3]));
const bytes = S.readBytes("assets/icon.bin");
const info = S.fileInfo("assets/icon.bin"); // { size, modified, ... }
S.createFolder("backups");
S.copyFile("assets/icon.bin", "backups/icon.bin");
S.listFiles("", true); // recursive tree, relative paths
S.moveFile("backups/icon.bin", "assets/icon.bin");
S.deleteFile("backups/icon.bin");
```

`openApp` resolves an executable name (`"notepad"`) against `PATH`,
`%WINDIR%\System32`, and `%WINDIR%`; otherwise the target is passed to
ShellExecuteW directly (so file paths and URLs work too). `openWith` runs
`app` with the quoted `file` path. `listInstalledApps` reads the standard
Windows uninstall registry keys and `App Paths`; `icon` is the `DisplayIcon`
path (without any `,index` suffix).

## Settings, profiling, sandbox (launcher)

- **Settings** (launcher header button): data-folder override (restart
  to apply), autostart-at-login (starts hidden in the tray), language
  Auto/English (English only today; Auto follows the Windows UI
  language), theme (System/Dark/Light), render backend
  (DirectComposition default vs HWND), sandbox mode, editor backend
  (WebView2+Monaco vs RichEdit), and network cap ceilings (`fetch_mb`,
  `download_mb`, `stream_mb`). Backend/sandbox/editor changes apply to
  experiences/editors started afterwards.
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

## Native UI (retained elements, native rendering)

Experience windows support a retained native element tree alongside the
immediate-mode `clear()/fillRect()/text()/image()` calls. No WebView2 is used.

- **Frame pacing**: the JS tick runs on a ~16 ms timer; `requestAnimationFrame(fn)`
  and `cancelAnimationFrame(id)` are available. Painting is coalesced into one
  synchronous frame per tick/event, with `WM_ERASEBKGND` suppressed.
- **Cursor**: `w.setCursor(style)` sets a native Win32 cursor for the window
  (`default`, `arrow`, `pointer`/`hand`, `text`, `wait`, `crosshair`,
  `notAllowed`, `sizeNS`, `sizeWE`, `sizeNESW`, `sizeNWSE`, `sizeAll`,
  `help`, or a path to a `.cur`/`.ani` file). Elements can also set
  `cursor` and `hoverCursor` and hover switches them automatically.
- **Typography**: `w.text(text, x, y, size, color, maxWidth?, opts?)` accepts
  `{font, weight, italic, locale, align, valign, wrap, ellipsis}`.
  `w.loadFont(relPath, family?)` registers a private `.ttf`/`.otf` from the
  experience folder; `w.measureText(text, size, opts?)` returns `{width,height}`.
- **Elements**: `w.createElement({type, x, y, width, height, radius, fill,
  hoverFill, opacity, text, textSize, font, weight, locale, align, valign,
  wrap, ellipsis, image, cursor, hoverCursor, transitionMs, easing,
  layout, gap, padding, clip, visible})` returns a handle with
  `set(prop, value)`, `animate(prop, to, ms, easing?)`, `append(child)`,
  `remove()`. Types: `container`, `rect`, `rounded`, `ellipse`,
  `text`, `image`. Root layout: `w.set(prop, value)`.
- **Layout**: `layout: "row"|"column"`, `gap`, `padding` ("1-4 comma
  numbers" or "top,right,bottom,left"), `layoutAlign` (start/center/end/
  stretch), `layoutJustify` (start/center/end/spaceBetween), `clip: true`.
- **Animations**: properties `x/y/width/height/radius/opacity/textSize/
  imageOpacity` and `fill` tween natively on the frame loop. Set
  `transitionMs` or call `animate(...)` with
  `easing: "easeOut"|"linear"|"easeInOut"`.

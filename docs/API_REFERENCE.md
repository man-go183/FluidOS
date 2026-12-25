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
| `Engine.createWindow(opts)` | window handle | `await` friendly. Opts: `title, x, y, width, height, style ("titled"\|"borderless"), shape ("rect"\|"rounded"\|"ellipse"), radius, alpha, alwaysOnTop, clickThrough` |
| `Engine.closeWindow(handleOrId)` | — | |
| `Engine.getWindowState(handleOrId)` | state object \| `null` | |
| `Engine.onEvent(fn)` | — | global handler, receives every event for every window of this experience |
| `Engine.log(...args)` | — | also `console.log/warn/error` → `data/<experience>/supervisor.log` |
| `Engine.fetch(url)` | `{ status, ok, text }` | blocking WinHTTP GET, http/https, body capped at 10 MiB. Toggle: `network` |
| `Engine.storage.set(key, value)` | `true` | string store, persisted |
| `Engine.storage.get(key)` | string \| `null` | |
| `Engine.storage.delete(key)` | boolean (existed) | |
| `Engine.storage.keys()` | `string[]` sorted | |
| `Engine.storage.clear()` | — | |
| `setTimeout(fn, ms, ...args)` / `setInterval` / `clearTimeout(id)` / `clearInterval(id)` | timer id | serviced from the message loop |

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
| `w.close()` | — | closing the last visible window ends the experience process |
| `w.getState()` | `{id,x,y,width,height,alpha,clickThrough,alwaysOnTop}` \| `null` | |
| `w.onMouseDown(fn)` `w.onMouseUp(fn)` `w.onMouseMove(fn)` `w.onMouseDoubleClick(fn)` `w.onKeyDown(fn)` `w.onKeyUp(fn)` | — | per-window handlers |
| `w.onEvent(fn)` | — | all event types for this window |
| `w.registerHotKey(mods, key, fn)` | hotkey id (number) | `mods`: `+`-joined `Ctrl/Control`, `Alt`, `Shift`, `Win` (or `""`). `key`: single letter/digit, `Space`, `Enter`, `Escape`, `Tab`, `Backspace`, `Delete`, `Insert`, `Home`, `End`, `PageUp`, `PageDown`, `ArrowUp/Down/Left/Right`, `F1`–`F12`. Handler receives a `hotkey` event with `keyCode` = id. Toggle: `hotkeys` |
| `w.unregisterHotKey(id)` | `true` | Toggle: `hotkeys` |

Esc is a normal `keyDown` event (virtual-key code 27). The engine never
force-closes on Esc — handle it in your script if you want Esc to close.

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
| `openUrl(url)` | `shell` | boolean (ShellExecute) |
| `openPath(path)` | `shell` | boolean (ShellExecute "open") |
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
| `fileExists(relPath)` | `files` | boolean |
| `listFiles(relPath)` | `files` | entry names sorted; directories end with `/` |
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

All 18 capability toggles live in the launcher per experience and persist in
`data/<experience>/permissions.json`, plus two header-row chips (see below).
Mapping:

| Toggle | APIs |
|---|---|
| `battery` | `battery()` |
| `volume` | `volume*`, `outputDevices`, `inputDevices`, `defaultOutput` |
| `media` | media keys, `playAudio`, `stopAudio`, `mediaSession` |
| `clipboard` | `clipboardGet/Set/Formats/Files` |
| `stats` | `cpu`, `memory`, `disk`, `uptimeSeconds`, `cpuCount`, `osVersion`, `computerName`, `userName`, `env`, `isElevated`, `drives`, `gpu` |
| `notify` | `notify`, `toast` |
| `screenshot` | `screenshot`, `screenshotRegion` |
| `shell` | `openUrl`, `openPath` |
| `network` | `Engine.fetch`, `network()` |
| `display` | `displays`, `screen` |
| `windows` | `listWindows`, `focusWindow`, `closeAppWindow` |
| `processes` | `processes`, `killProcess` |
| `files` | `readFile`, `writeFile`, `fileExists`, `listFiles`, `watchFolder` |
| `registry` | `registryRead`, `registryWriteString` |
| `hotkeys` | `registerHotKey`, `unregisterHotKey` |
| `brightness` | `brightness`, `setBrightness` |
| `wifi` | `wifi`, `wifiConnect` |
| `devices` | `printers`, `bluetoothDevices` |
| Sandbox (per-experience chip) | launch token: ON = restricted Low-integrity sandbox (default); OFF = full-user token with Job limits (confirmation required; explicit per-experience choice wins over the Settings default) |
| Write files (chip, shown only while sandbox is OFF; reset OFF on every sandbox ON→OFF transition) | `writeFile`, `registryWriteString` — only consulted while sandbox is OFF; sandboxed writes and `storage.*` are unaffected |
| CPU (per-experience chip, preset cycle) | Job Object CPU-rate hard cap in cores (0.5/1/2/4); per-experience value clamped by the Settings ceiling (default 2 cores, max 4) |
| Disk data (per-experience chip, preset cycle) | `data/<experience>/` quota (64 MiB/256 MiB/1 GiB presets): `storage.set` rejects over-quota writes, supervisor warns on breach; clamped by the Settings ceiling (default 256 MiB) |
| Sandbox fail-closed (Settings toggle) | ON: a failed sandbox spawn refuses to launch instead of falling back to the weaker Job-only spawn |

Sensitive calls (`clipboardSet`, `screenshot`, `screenshotRegion`, `openUrl`, `openPath`, `registryWriteString`, `killProcess`, `writeFile`, `download`) write an `AUDIT` line (api + experience) to the experience log.

## Settings, profiling, sandbox (launcher)

- **Settings** (launcher header button): data-folder override (restart
  to apply), autostart-at-login (starts hidden in the tray), language
  Auto/English (English only today; Auto follows the Windows UI
  language), render backend (HWND default vs DirectComposition),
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
